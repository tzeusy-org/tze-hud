//! Ephemeral, strictly click-through spatial callouts (`callout:overlay`).
//!
//! Callouts are runtime-owned, finite-TTL visual annotations addressed in
//! normalized `0..=1` coordinates relative to either the foreground window
//! captured at admission or a display. They carry no hit regions, never steal
//! focus, obey safe mode and owner visibility, and auto-hide when an anchored
//! window is occluded or minimized while continuing to advance their TTL.

use crate::graph::SceneGraph;
use crate::types::{Rect, SceneId};

pub const CALLOUT_SURFACE: &str = "callout:overlay";
pub const CALLOUT_PERMISSION: &str = "publish_callout";
pub const DEFAULT_CALLOUT_TTL_MS: u64 = 8_000;
pub const MAX_CALLOUT_TTL_MS: u64 = 30_000;
pub const MAX_CALLOUT_DELAY_MS: u64 = 300_000;
pub const MAX_CALLOUTS_PER_SESSION: usize = 6;
pub const MAX_CALLOUTS_GLOBAL: usize = 12;
pub const MAX_CALLOUT_KEY_BYTES: usize = 128;
pub const MAX_CALLOUT_LABEL_BYTES: usize = 64;
/// Finite one-shot arrive ease/pulse duration in microseconds (350 ms).
pub const CALLOUT_ARRIVE_US: u64 = 350_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CalloutTone {
    #[default]
    Accent,
    Info,
    Caution,
    Danger,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CalloutRadius {
    S,
    #[default]
    M,
    L,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CalloutShape {
    Box {
        rect: [f32; 4],
    },
    Ring {
        point: [f32; 2],
        radius: CalloutRadius,
    },
    Spot {
        point: [f32; 2],
        radius: CalloutRadius,
    },
    Arrow {
        from: Option<[f32; 2]>,
        to: [f32; 2],
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CalloutTargetSpec {
    Foreground,
    DisplayPrimary,
    DisplayKey(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct CalloutPayload {
    pub target: CalloutTargetSpec,
    pub shape: CalloutShape,
    pub label: Option<String>,
    pub tone: CalloutTone,
}

/// Runtime-only resolved anchor provenance. Never serialized to agents.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ForegroundWindowAnchor {
    pub hwnd: isize,
    pub pid: u32,
    pub rect: Rect,
}

/// Platform hook supplied by the runtime to capture the active external window
/// at callout admission without introducing OS dependencies into MCP.
pub trait ForegroundWindowResolver: Send + Sync + std::fmt::Debug {
    fn resolve_foreground(&self) -> Option<ForegroundWindowAnchor>;
}

#[derive(Clone, Debug, PartialEq)]
pub enum CalloutAnchor {
    Window {
        hwnd: isize,
        pid: u32,
        rect: Rect,
        occluded_by_foreground: bool,
        hidden_or_minimized: bool,
    },
    DisplayPrimary,
    DisplayKey(String),
}

impl CalloutAnchor {
    pub fn is_window(&self) -> bool {
        matches!(self, Self::Window { .. })
    }

    pub fn is_visible(&self) -> bool {
        match self {
            Self::Window {
                occluded_by_foreground,
                hidden_or_minimized,
                ..
            } => !*occluded_by_foreground && !*hidden_or_minimized,
            Self::DisplayPrimary | Self::DisplayKey(_) => true,
        }
    }

    fn same_target(&self, other: &Self) -> bool {
        match (self, other) {
            (
                Self::Window {
                    hwnd: a, pid: pa, ..
                },
                Self::Window {
                    hwnd: b, pid: pb, ..
                },
            ) => a == b && pa == pb,
            (Self::DisplayPrimary, Self::DisplayPrimary) => true,
            (Self::DisplayKey(a), Self::DisplayKey(b)) => a == b,
            _ => false,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct CalloutRecord {
    pub id: SceneId,
    pub publisher_namespace: String,
    pub origin: Option<SceneId>,
    pub key: Option<String>,
    pub payload: CalloutPayload,
    pub anchor: CalloutAnchor,
    pub presented_at_us: u64,
    pub expires_at_us: u64,
    pub arrive_started_us: u64,
}

#[derive(Clone, Debug, PartialEq)]
pub struct ScheduledCallout {
    pub id: SceneId,
    pub publisher_namespace: String,
    pub origin: Option<SceneId>,
    pub key: Option<String>,
    pub payload: CalloutPayload,
    pub anchor: CalloutAnchor,
    pub present_at_us: u64,
    pub ttl_ms: u64,
}

#[derive(Clone, Debug, Default)]
pub struct CalloutStore {
    pub active: Vec<CalloutRecord>,
    pub scheduled: Vec<ScheduledCallout>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CalloutError {
    pub code: &'static str,
    pub hint: String,
}

impl CalloutError {
    pub fn new(code: &'static str, hint: impl Into<String>) -> Self {
        Self {
            code,
            hint: hint.into(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CalloutReceipt {
    pub id: SceneId,
    pub expires_in_ms: u64,
}

fn valid_unit(v: f32) -> bool {
    v.is_finite() && (0.0..=1.0).contains(&v)
}

pub fn validate_callout_key(key: &str) -> Result<(), CalloutError> {
    if key.is_empty() || key.len() > MAX_CALLOUT_KEY_BYTES {
        return Err(CalloutError::new(
            "INVALID_ARGUMENT",
            format!("callout key must be 1..={MAX_CALLOUT_KEY_BYTES} UTF-8 bytes"),
        ));
    }
    Ok(())
}

pub fn validate_callout_payload(payload: &CalloutPayload) -> Result<(), CalloutError> {
    if let CalloutTargetSpec::DisplayKey(k) = &payload.target
        && k.trim().is_empty()
    {
        return Err(CalloutError::new(
            "INVALID_ARGUMENT",
            "callout display target key must not be empty",
        ));
    }
    match payload.shape {
        CalloutShape::Box { rect: [x, y, w, h] } => {
            if !(valid_unit(x)
                && valid_unit(y)
                && w.is_finite()
                && h.is_finite()
                && w > 0.0
                && h > 0.0
                && x + w <= 1.0 + 1e-5
                && y + h <= 1.0 + 1e-5)
            {
                return Err(CalloutError::new(
                    "INVALID_ARGUMENT",
                    "box rect must be [x,y,w,h] in 0..=1 with w>0, h>0, x+w<=1, y+h<=1",
                ));
            }
        }
        CalloutShape::Ring { point: [x, y], .. } | CalloutShape::Spot { point: [x, y], .. } => {
            if !(valid_unit(x) && valid_unit(y)) {
                return Err(CalloutError::new(
                    "INVALID_ARGUMENT",
                    "callout point must be [x,y] in 0..=1",
                ));
            }
        }
        CalloutShape::Arrow { from, to: [tx, ty] } => {
            if !(valid_unit(tx) && valid_unit(ty)) {
                return Err(CalloutError::new(
                    "INVALID_ARGUMENT",
                    "arrow target must be [x,y] in 0..=1",
                ));
            }
            if let Some([fx, fy]) = from {
                if !(valid_unit(fx) && valid_unit(fy)) {
                    return Err(CalloutError::new(
                        "INVALID_ARGUMENT",
                        "arrow from must be [x,y] in 0..=1",
                    ));
                }
                if (fx - tx).hypot(fy - ty) < 1e-4 {
                    return Err(CalloutError::new(
                        "INVALID_ARGUMENT",
                        "arrow from and to must differ",
                    ));
                }
            }
        }
    }
    if let Some(label) = &payload.label
        && (label.trim().is_empty()
            || label.len() > MAX_CALLOUT_LABEL_BYTES
            || label.chars().any(|c| c.is_control()))
    {
        return Err(CalloutError::new(
            "INVALID_ARGUMENT",
            format!("callout label must be 1..={MAX_CALLOUT_LABEL_BYTES} single-line UTF-8 bytes"),
        ));
    }
    Ok(())
}

pub fn validate_callout_ttl(ttl_ms: u64) -> Result<(), CalloutError> {
    if ttl_ms == 0 || ttl_ms > MAX_CALLOUT_TTL_MS {
        return Err(CalloutError::new(
            "INVALID_ARGUMENT",
            format!("callouts require finite ttl_ms 1..={MAX_CALLOUT_TTL_MS}"),
        ));
    }
    Ok(())
}

fn rect_eq(a: Rect, b: Rect) -> bool {
    a.x.to_bits() == b.x.to_bits()
        && a.y.to_bits() == b.y.to_bits()
        && a.width.to_bits() == b.width.to_bits()
        && a.height.to_bits() == b.height.to_bits()
}

impl SceneGraph {
    /// Whether callouts are visible under the owner's visibility toggles.
    pub fn callouts_shown(&self) -> bool {
        !self.overlay.owner_hidden.zones
    }

    pub fn active_callouts(&self) -> &[CalloutRecord] {
        &self.callouts.active
    }

    pub fn scheduled_callouts(&self) -> &[ScheduledCallout] {
        &self.callouts.scheduled
    }

    /// Visible callouts ready to paint (owner-shown and not occluded/minimized).
    pub fn shown_callouts(&self) -> impl Iterator<Item = &CalloutRecord> {
        let shown = self.callouts_shown();
        self.callouts
            .active
            .iter()
            .filter(move |c| shown && c.anchor.is_visible())
    }

    /// Effective expiry accounting for safe-mode pause elapsed time.
    pub fn callout_effective_expiry_us(&self, record: &CalloutRecord) -> u64 {
        record.expires_at_us.saturating_add(
            self.overlay
                .widget_ttls_paused_at_wall_us
                .map_or(0, |start| self.now_wall_us().saturating_sub(start)),
        )
    }

    /// Latest remaining expiry in ms for `namespace` across live active and
    /// scheduled callouts. Already-expired un-swept active entries are omitted.
    pub fn callout_holding_expires_in_ms(&self, namespace: &str) -> Option<u64> {
        let now = self.now_wall_us();
        let active = self
            .callouts
            .active
            .iter()
            .filter(|c| c.publisher_namespace == namespace)
            .map(|c| self.callout_effective_expiry_us(c))
            .filter(|exp| *exp > now);
        let scheduled = self
            .callouts
            .scheduled
            .iter()
            .filter(|c| c.publisher_namespace == namespace)
            .map(|c| {
                let pause_shift = self
                    .overlay
                    .widget_ttls_paused_at_wall_us
                    .map_or(0, |s| now.saturating_sub(s));
                c.present_at_us
                    .saturating_add(pause_shift)
                    .saturating_add(c.ttl_ms.saturating_mul(1_000))
            })
            .filter(|exp| *exp > now);
        active
            .chain(scheduled)
            .max()
            .map(|exp| exp.saturating_sub(now) / 1_000)
    }

    /// Admit or schedule an ephemeral callout.
    #[allow(clippy::too_many_arguments)]
    pub fn publish_callout(
        &mut self,
        namespace: &str,
        origin: Option<SceneId>,
        key: Option<String>,
        payload: CalloutPayload,
        anchor: CalloutAnchor,
        ttl_ms: u64,
        delay_ms: u64,
    ) -> Result<CalloutReceipt, CalloutError> {
        if self.widget_time_paused() {
            return Err(CalloutError::new(
                "SAFE_MODE_ACTIVE",
                "agents are paused; retry after resume",
            ));
        }
        validate_callout_payload(&payload)?;
        validate_callout_ttl(ttl_ms)?;
        if let Some(ref k) = key {
            validate_callout_key(k)?;
        }
        if delay_ms > MAX_CALLOUT_DELAY_MS {
            return Err(CalloutError::new(
                "TIMESTAMP_TOO_FUTURE",
                format!("delay_ms must be <= {MAX_CALLOUT_DELAY_MS}"),
            ));
        }

        // Sweep any already-expired callouts first so stale entries never block admission.
        self.sweep_callouts();

        let replacing_active = key.as_deref().is_some_and(|k| {
            self.callouts
                .active
                .iter()
                .any(|c| c.publisher_namespace == namespace && c.key.as_deref() == Some(k))
        });
        let replacing_scheduled = key.as_deref().is_some_and(|k| {
            self.callouts
                .scheduled
                .iter()
                .any(|c| c.publisher_namespace == namespace && c.key.as_deref() == Some(k))
        });
        let slots_freed =
            usize::from(replacing_scheduled) + usize::from(delay_ms == 0 && replacing_active);

        let ns_count = self
            .callouts
            .active
            .iter()
            .filter(|c| c.publisher_namespace == namespace)
            .count()
            + self
                .callouts
                .scheduled
                .iter()
                .filter(|c| c.publisher_namespace == namespace)
                .count();
        let total_count = self.callouts.active.len() + self.callouts.scheduled.len();
        if ns_count.saturating_sub(slots_freed) >= MAX_CALLOUTS_PER_SESSION
            || total_count.saturating_sub(slots_freed) >= MAX_CALLOUTS_GLOBAL
        {
            return Err(CalloutError::new(
                "CONTENT_REJECTED",
                "callout limit reached; clear or replace by key",
            ));
        }

        // Keyed publish cancels any pending scheduled callout with the same key.
        if let Some(ref k) = key {
            self.callouts
                .scheduled
                .retain(|c| !(c.publisher_namespace == namespace && c.key.as_deref() == Some(k)));
        }

        let now_us = self.now_wall_us();
        let id = SceneId::new();
        if delay_ms > 0 {
            let present_at_us = now_us.saturating_add(delay_ms.saturating_mul(1_000));
            self.callouts.scheduled.push(ScheduledCallout {
                id,
                publisher_namespace: namespace.to_owned(),
                origin,
                key,
                payload,
                anchor,
                present_at_us,
                ttl_ms,
            });
            return Ok(CalloutReceipt {
                id,
                expires_in_ms: delay_ms.saturating_add(ttl_ms),
            });
        }

        let expires_at_us = now_us.saturating_add(ttl_ms.saturating_mul(1_000));
        if let Some(ref k) = key
            && let Some(existing) = self
                .callouts
                .active
                .iter_mut()
                .find(|c| c.publisher_namespace == namespace && c.key.as_deref() == Some(k))
        {
            let keep_arrive = existing.anchor.same_target(&anchor);
            existing.id = id;
            existing.origin = origin;
            existing.payload = payload;
            existing.anchor = anchor;
            existing.presented_at_us = now_us;
            existing.expires_at_us = expires_at_us;
            if !keep_arrive {
                existing.arrive_started_us = now_us;
            }
        } else {
            self.callouts.active.push(CalloutRecord {
                id,
                publisher_namespace: namespace.to_owned(),
                origin,
                key,
                payload,
                anchor,
                presented_at_us: now_us,
                expires_at_us,
                arrive_started_us: now_us,
            });
        }
        self.version += 1;
        Ok(CalloutReceipt {
            id,
            expires_in_ms: ttl_ms,
        })
    }

    /// Extend finite TTL on active and scheduled callouts owned by `namespace`.
    pub fn hold_callouts(&mut self, namespace: &str, ttl_ms: u64) -> Result<u64, CalloutError> {
        if self.widget_time_paused() {
            return Err(CalloutError::new(
                "SAFE_MODE_ACTIVE",
                "agents are paused; retry after resume",
            ));
        }
        validate_callout_ttl(ttl_ms)?;
        self.sweep_callouts();

        let now_us = self.now_wall_us();
        let new_expiry = now_us.saturating_add(ttl_ms.saturating_mul(1_000));
        let mut held = false;
        let mut max_exp = 0u64;
        for record in &mut self.callouts.active {
            if record.publisher_namespace == namespace {
                record.expires_at_us = new_expiry;
                held = true;
                max_exp = max_exp.max(new_expiry);
            }
        }
        for scheduled in &mut self.callouts.scheduled {
            if scheduled.publisher_namespace == namespace {
                scheduled.ttl_ms = ttl_ms;
                held = true;
                max_exp = max_exp.max(
                    scheduled
                        .present_at_us
                        .saturating_add(ttl_ms.saturating_mul(1_000)),
                );
            }
        }
        if !held {
            return Err(CalloutError::new(
                "NOT_HELD",
                "no active callout to extend; call hud_publish",
            ));
        }
        Ok(max_exp.saturating_sub(now_us) / 1_000)
    }

    /// Clear one keyed callout or all callouts for `namespace`.
    pub fn clear_callouts(
        &mut self,
        namespace: &str,
        key: Option<&str>,
    ) -> Result<usize, CalloutError> {
        if let Some(k) = key {
            validate_callout_key(k)?;
        }
        let before = self.callouts.active.len() + self.callouts.scheduled.len();
        self.callouts.active.retain(|c| {
            !(c.publisher_namespace == namespace && key.is_none_or(|k| c.key.as_deref() == Some(k)))
        });
        self.callouts.scheduled.retain(|c| {
            !(c.publisher_namespace == namespace && key.is_none_or(|k| c.key.as_deref() == Some(k)))
        });
        let removed = before - (self.callouts.active.len() + self.callouts.scheduled.len());
        if removed > 0 {
            self.version += 1;
        }
        Ok(removed)
    }

    /// Remove callouts owned by namespaces matching `owns` (agent Clear / scope release).
    pub(crate) fn clear_callouts_where(&mut self, owns: impl Fn(&str) -> bool) -> usize {
        let before = self.callouts.active.len() + self.callouts.scheduled.len();
        self.callouts
            .active
            .retain(|c| !owns(&c.publisher_namespace));
        self.callouts
            .scheduled
            .retain(|c| !owns(&c.publisher_namespace));
        before - (self.callouts.active.len() + self.callouts.scheduled.len())
    }

    /// Remove callouts belonging to a disconnected resident stream origin.
    pub fn clear_callouts_for_origin(&mut self, origin: SceneId) -> usize {
        let before = self.callouts.active.len() + self.callouts.scheduled.len();
        self.callouts.active.retain(|c| c.origin != Some(origin));
        self.callouts.scheduled.retain(|c| c.origin != Some(origin));
        let removed = before - (self.callouts.active.len() + self.callouts.scheduled.len());
        if removed > 0 {
            self.version += 1;
        }
        removed
    }

    /// Promote due scheduled callouts and drop expired active callouts.
    pub fn sweep_callouts(&mut self) -> bool {
        if self.widget_time_paused() {
            return false;
        }
        let now_us = self.now_wall_us();
        let mut changed = false;

        let before_active = self.callouts.active.len();
        self.callouts.active.retain(|c| c.expires_at_us > now_us);
        if self.callouts.active.len() != before_active {
            changed = true;
        }

        if self
            .callouts
            .scheduled
            .iter()
            .any(|s| s.present_at_us <= now_us)
        {
            let (mut due, pending): (Vec<_>, Vec<_>) = std::mem::take(&mut self.callouts.scheduled)
                .into_iter()
                .partition(|s| s.present_at_us <= now_us);
            self.callouts.scheduled = pending;
            due.sort_by_key(|s| s.present_at_us);
            for s in due {
                let expires_at_us = now_us.saturating_add(s.ttl_ms.saturating_mul(1_000));
                if let Some(ref k) = s.key
                    && let Some(existing) = self.callouts.active.iter_mut().find(|c| {
                        c.publisher_namespace == s.publisher_namespace
                            && c.key.as_deref() == Some(k)
                    })
                {
                    let keep_arrive = existing.anchor.same_target(&s.anchor);
                    existing.id = s.id;
                    existing.origin = s.origin;
                    existing.payload = s.payload;
                    existing.anchor = s.anchor;
                    existing.presented_at_us = now_us;
                    existing.expires_at_us = expires_at_us;
                    if !keep_arrive {
                        existing.arrive_started_us = now_us;
                    }
                    changed = true;
                    continue;
                }
                let ns_active = self
                    .callouts
                    .active
                    .iter()
                    .filter(|c| c.publisher_namespace == s.publisher_namespace)
                    .count();
                if ns_active < MAX_CALLOUTS_PER_SESSION
                    && self.callouts.active.len() < MAX_CALLOUTS_GLOBAL
                {
                    self.callouts.active.push(CalloutRecord {
                        id: s.id,
                        publisher_namespace: s.publisher_namespace,
                        origin: s.origin,
                        key: s.key,
                        payload: s.payload,
                        anchor: s.anchor,
                        presented_at_us: now_us,
                        expires_at_us,
                        arrive_started_us: now_us,
                    });
                    changed = true;
                }
            }
        }

        if changed {
            self.version += 1;
        }
        changed
    }

    pub(crate) fn next_callout_expiry_wall_us(&self) -> Option<u64> {
        if self.widget_time_paused() {
            return None;
        }
        self.callouts.active.iter().map(|c| c.expires_at_us).min()
    }

    pub(crate) fn next_scheduled_callout_wall_us(&self) -> Option<u64> {
        if self.widget_time_paused() {
            return None;
        }
        self.callouts
            .scheduled
            .iter()
            .map(|c| c.present_at_us)
            .min()
    }

    /// Shift callout TTL deadlines by safe-mode pause duration on resume.
    /// `arrive_started_us` is intentionally not shifted so paused callouts stay
    /// cleanly settled instead of snapping backwards on resume.
    pub(crate) fn resume_callout_ttls(&mut self, elapsed_us: u64) {
        for record in &mut self.callouts.active {
            record.expires_at_us = record.expires_at_us.saturating_add(elapsed_us);
        }
        for scheduled in &mut self.callouts.scheduled {
            scheduled.present_at_us = scheduled.present_at_us.saturating_add(elapsed_us);
        }
    }

    // ─── Live window anchor tracking hooks ───────────────────────────────

    /// True whenever at least one active or scheduled callout is anchored to a window.
    /// Drives on-demand `0 -> 1` arm and `1 -> 0` disarm of `SetWinEventHook`.
    pub fn has_window_anchored_callouts(&self) -> bool {
        self.callouts.active.iter().any(|c| c.anchor.is_window())
            || self.callouts.scheduled.iter().any(|c| c.anchor.is_window())
    }

    /// Unique `(hwnd, pid)` targets currently tracked by active or scheduled callouts.
    pub fn tracked_callout_windows(&self) -> Vec<(isize, u32)> {
        let mut out = Vec::new();
        let mut push = |anchor: &CalloutAnchor| {
            if let CalloutAnchor::Window { hwnd, pid, .. } = *anchor
                && !out.contains(&(hwnd, pid))
            {
                out.push((hwnd, pid));
            }
        };
        for c in &self.callouts.active {
            push(&c.anchor);
        }
        for c in &self.callouts.scheduled {
            push(&c.anchor);
        }
        out
    }

    /// Update foreground occlusion on all window-anchored callouts.
    /// Bumps `geometry_epoch` only when owner-visible effective visibility flips.
    pub fn apply_callout_foreground(&mut self, fg_hwnd: Option<isize>) -> bool {
        let shown = self.callouts_shown();
        let mut visible_changed = false;
        for record in &mut self.callouts.active {
            if let CalloutAnchor::Window {
                hwnd,
                occluded_by_foreground,
                hidden_or_minimized,
                ..
            } = &mut record.anchor
            {
                let was_visible = !*occluded_by_foreground && !*hidden_or_minimized;
                let next = fg_hwnd != Some(*hwnd);
                if *occluded_by_foreground != next {
                    *occluded_by_foreground = next;
                    let is_visible = !*occluded_by_foreground && !*hidden_or_minimized;
                    if shown && was_visible != is_visible {
                        visible_changed = true;
                    }
                }
            }
        }
        for scheduled in &mut self.callouts.scheduled {
            if let CalloutAnchor::Window {
                hwnd,
                occluded_by_foreground,
                ..
            } = &mut scheduled.anchor
            {
                *occluded_by_foreground = fg_hwnd != Some(*hwnd);
            }
        }
        if visible_changed {
            self.bump_geometry_epoch();
        }
        visible_changed
    }

    /// Update bounds for callouts anchored to `(hwnd, pid)`. Retires only
    /// mismatched-PID entries on that `hwnd` so fresh anchors on a reused HWND survive.
    pub fn apply_callout_window_rect(&mut self, hwnd: isize, pid: u32, rect: Rect) -> bool {
        let shown = self.callouts_shown();
        let mut pid_mismatch = false;
        let mut visible_moved = false;
        for record in &mut self.callouts.active {
            if let CalloutAnchor::Window {
                hwnd: h,
                pid: p,
                rect: r,
                occluded_by_foreground,
                hidden_or_minimized,
            } = &mut record.anchor
                && *h == hwnd
            {
                if *p != pid {
                    pid_mismatch = true;
                } else if !rect_eq(*r, rect) {
                    *r = rect;
                    if shown && !*occluded_by_foreground && !*hidden_or_minimized {
                        visible_moved = true;
                    }
                }
            }
        }
        for scheduled in &mut self.callouts.scheduled {
            if let CalloutAnchor::Window {
                hwnd: h,
                pid: p,
                rect: r,
                ..
            } = &mut scheduled.anchor
                && *h == hwnd
            {
                if *p != pid {
                    pid_mismatch = true;
                } else {
                    *r = rect;
                }
            }
        }
        let retired = pid_mismatch && self.retire_callout_window_other_pid(hwnd, pid);
        if visible_moved {
            self.bump_geometry_epoch();
        }
        visible_moved || retired
    }

    /// Toggle minimized/hidden visibility for callouts anchored to `(hwnd, pid)`.
    pub fn apply_callout_window_visibility(
        &mut self,
        hwnd: isize,
        pid: u32,
        hidden_or_minimized: bool,
    ) -> bool {
        let shown = self.callouts_shown();
        let mut visible_changed = false;
        let mut pid_mismatch = false;
        for record in &mut self.callouts.active {
            if let CalloutAnchor::Window {
                hwnd: h,
                pid: p,
                occluded_by_foreground,
                hidden_or_minimized: flag,
                ..
            } = &mut record.anchor
                && *h == hwnd
            {
                if *p != pid {
                    pid_mismatch = true;
                } else if *flag != hidden_or_minimized {
                    let was_visible = !*occluded_by_foreground && !*flag;
                    *flag = hidden_or_minimized;
                    let is_visible = !*occluded_by_foreground && !*flag;
                    if shown && was_visible != is_visible {
                        visible_changed = true;
                    }
                }
            }
        }
        for scheduled in &mut self.callouts.scheduled {
            if let CalloutAnchor::Window {
                hwnd: h,
                pid: p,
                hidden_or_minimized: flag,
                ..
            } = &mut scheduled.anchor
                && *h == hwnd
            {
                if *p != pid {
                    pid_mismatch = true;
                } else {
                    *flag = hidden_or_minimized;
                }
            }
        }
        let retired = pid_mismatch && self.retire_callout_window_other_pid(hwnd, pid);
        if visible_changed {
            self.bump_geometry_epoch();
        }
        visible_changed || retired
    }

    fn retire_callout_window_other_pid(&mut self, hwnd: isize, live_pid: u32) -> bool {
        let before = self.callouts.active.len() + self.callouts.scheduled.len();
        let stale = |anchor: &CalloutAnchor| matches!(*anchor, CalloutAnchor::Window { hwnd: h, pid: p, .. } if h == hwnd && p != live_pid);
        self.callouts.active.retain(|c| !stale(&c.anchor));
        self.callouts.scheduled.retain(|c| !stale(&c.anchor));
        let removed = before - (self.callouts.active.len() + self.callouts.scheduled.len());
        if removed > 0 {
            self.version += 1;
        }
        removed > 0
    }

    /// Retire all active and scheduled callouts anchored to destroyed/invalid `hwnd`.
    pub fn retire_callout_window(&mut self, hwnd: isize) -> bool {
        let before = self.callouts.active.len() + self.callouts.scheduled.len();
        self.callouts
            .active
            .retain(|c| !matches!(c.anchor, CalloutAnchor::Window { hwnd: h, .. } if h == hwnd));
        self.callouts
            .scheduled
            .retain(|c| !matches!(c.anchor, CalloutAnchor::Window { hwnd: h, .. } if h == hwnd));
        let removed = before - (self.callouts.active.len() + self.callouts.scheduled.len());
        if removed > 0 {
            self.version += 1;
        }
        removed > 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TestClock;
    use std::sync::Arc;

    fn sample_box() -> CalloutPayload {
        CalloutPayload {
            target: CalloutTargetSpec::Foreground,
            shape: CalloutShape::Box {
                rect: [0.1, 0.2, 0.3, 0.2],
            },
            label: Some("Click here".into()),
            tone: CalloutTone::Accent,
        }
    }

    fn win_anchor(hwnd: isize, pid: u32, rect: Rect) -> CalloutAnchor {
        CalloutAnchor::Window {
            hwnd,
            pid,
            rect,
            occluded_by_foreground: false,
            hidden_or_minimized: false,
        }
    }

    #[test]
    fn validation_rejects_bad_bounds_ttl_and_labels() {
        let clock = Arc::new(TestClock::new(1_000));
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, clock);

        // ttl_ms = 0 and > MAX rejected
        assert_eq!(
            scene
                .publish_callout(
                    "a",
                    None,
                    None,
                    sample_box(),
                    CalloutAnchor::DisplayPrimary,
                    0,
                    0
                )
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
        assert_eq!(
            scene
                .publish_callout(
                    "a",
                    None,
                    None,
                    sample_box(),
                    CalloutAnchor::DisplayPrimary,
                    MAX_CALLOUT_TTL_MS + 1,
                    0
                )
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );

        // Out-of-bounds box rejected
        let mut bad_box = sample_box();
        bad_box.shape = CalloutShape::Box {
            rect: [0.8, 0.2, 0.3, 0.2],
        };
        assert_eq!(
            scene
                .publish_callout(
                    "a",
                    None,
                    None,
                    bad_box,
                    CalloutAnchor::DisplayPrimary,
                    5_000,
                    0
                )
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );

        // Multiline or oversized label rejected
        let mut bad_label = sample_box();
        bad_label.label = Some("line1\nline2".into());
        assert_eq!(
            scene
                .publish_callout(
                    "a",
                    None,
                    None,
                    bad_label,
                    CalloutAnchor::DisplayPrimary,
                    5_000,
                    0
                )
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );
    }

    #[test]
    fn live_follow_occlusion_destroy_pid_reuse_and_expiry() {
        let clock = Arc::new(TestClock::new(1_000));
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
        assert!(!scene.has_window_anchored_callouts());

        let r1 = Rect::new(100.0, 100.0, 800.0, 600.0);
        let receipt = scene
            .publish_callout(
                "agent-1",
                None,
                Some("step".into()),
                sample_box(),
                win_anchor(42, 999, r1),
                5_000,
                0,
            )
            .unwrap();
        assert_eq!(receipt.expires_in_ms, 5_000);
        assert!(scene.has_window_anchored_callouts());
        assert_eq!(scene.shown_callouts().count(), 1);

        // Live move updates rect and bumps geometry_epoch without changing version
        let v_before = scene.version;
        let g_before = scene.geometry_epoch;
        let r2 = Rect::new(250.0, 140.0, 900.0, 650.0);
        assert!(scene.apply_callout_window_rect(42, 999, r2));
        assert_eq!(scene.version, v_before);
        assert_eq!(scene.geometry_epoch, g_before + 1);

        // Alt+Tab hides callout while TTL advances
        assert!(scene.apply_callout_foreground(Some(77)));
        assert_eq!(scene.shown_callouts().count(), 0);
        clock.advance_us(2_000_000);
        assert!(!scene.sweep_callouts());

        // Switching back before expiry restores visibility at r2
        assert!(scene.apply_callout_foreground(Some(42)));
        let visible: Vec<_> = scene.shown_callouts().collect();
        assert_eq!(visible.len(), 1);
        assert!(matches!(visible[0].anchor, CalloutAnchor::Window { rect, .. } if rect == r2));

        // PID reuse on same HWND retires callout immediately
        assert!(scene.apply_callout_window_rect(42, 1234, r2));
        assert!(!scene.has_window_anchored_callouts());
        assert_eq!(scene.active_callouts().len(), 0);
    }

    #[test]
    fn caps_key_replace_safe_mode_and_delay_admission_capture() {
        let clock = Arc::new(TestClock::new(10_000));
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
        let r1 = Rect::new(0.0, 0.0, 640.0, 480.0);

        for i in 0..MAX_CALLOUTS_PER_SESSION {
            scene
                .publish_callout(
                    "a",
                    None,
                    Some(format!("k{i}")),
                    sample_box(),
                    win_anchor(10, 1, r1),
                    8_000,
                    0,
                )
                .unwrap();
        }
        // 7th distinct key rejected
        assert_eq!(
            scene
                .publish_callout(
                    "a",
                    None,
                    Some("overflow".into()),
                    sample_box(),
                    win_anchor(10, 1, r1),
                    8_000,
                    0,
                )
                .unwrap_err()
                .code,
            "CONTENT_REJECTED"
        );
        // Replacing existing key succeeds and preserves arrive_started_us on same anchor
        let orig_arrive = scene.active_callouts()[0].arrive_started_us;
        clock.advance_us(1_000_000);
        scene
            .publish_callout(
                "a",
                None,
                Some("k0".into()),
                sample_box(),
                win_anchor(10, 1, r1),
                8_000,
                0,
            )
            .unwrap();
        assert_eq!(scene.active_callouts()[0].arrive_started_us, orig_arrive);

        // Safe mode freezes TTL and refuses new publishes / holds
        scene.pause_widget_ttls();
        assert_eq!(
            scene.hold_callouts("a", 5_000).unwrap_err().code,
            "SAFE_MODE_ACTIVE"
        );
        clock.advance_us(20_000_000);
        assert!(!scene.sweep_callouts());
        scene.resume_widget_ttls();
        assert_eq!(scene.active_callouts().len(), MAX_CALLOUTS_PER_SESSION);

        // Clear all and test delayed publish + window destroy before presentation
        assert_eq!(
            scene.clear_callouts("a", None).unwrap(),
            MAX_CALLOUTS_PER_SESSION
        );
        scene
            .publish_callout(
                "a",
                None,
                Some("delayed".into()),
                sample_box(),
                win_anchor(55, 2, r1),
                5_000,
                2_000,
            )
            .unwrap();
        assert!(scene.has_window_anchored_callouts());
        assert!(scene.retire_callout_window(55));
        clock.advance_us(3_000_000);
        assert!(!scene.sweep_callouts());
        assert!(scene.active_callouts().is_empty());
    }

    #[test]
    fn holdings_reclaim_global_cap_pid_isolation_and_hidden_zero_churn() {
        let clock = Arc::new(TestClock::new(10_000));
        let mut scene = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
        let r1 = Rect::new(0.0, 0.0, 500.0, 400.0);

        // Degenerate arrow rejected
        let mut deg_arrow = sample_box();
        deg_arrow.shape = CalloutShape::Arrow {
            from: Some([0.5, 0.5]),
            to: [0.5, 0.5],
        };
        assert_eq!(
            scene
                .publish_callout(
                    "a",
                    None,
                    None,
                    deg_arrow,
                    CalloutAnchor::DisplayPrimary,
                    5_000,
                    0
                )
                .unwrap_err()
                .code,
            "INVALID_ARGUMENT"
        );

        // Callout-only agent counted in AgentHoldings and cleared by reclaim_agent / origin
        let origin = SceneId::new();
        scene
            .publish_callout(
                "solo",
                Some(origin),
                Some("c1".into()),
                sample_box(),
                win_anchor(10, 1, r1),
                5_000,
                0,
            )
            .unwrap();
        assert_eq!(scene.agent_holdings("solo").callouts, 1);
        assert!(scene.clear_publications_for_origin(origin));
        assert_eq!(scene.agent_holdings("solo").callouts, 0);

        scene
            .publish_callout(
                "solo",
                None,
                Some("c1".into()),
                sample_box(),
                win_anchor(10, 1, r1),
                5_000,
                0,
            )
            .unwrap();
        let reclaimed = scene.reclaim_agent("solo");
        assert_eq!(reclaimed.cleared.callouts, 1);
        assert!(scene.active_callouts().is_empty());

        // Hidden by owner or occluded produces zero geometry_epoch churn on move
        scene
            .publish_callout(
                "a",
                None,
                Some("k1".into()),
                sample_box(),
                win_anchor(20, 1, r1),
                5_000,
                0,
            )
            .unwrap();
        scene.set_owner_hidden(crate::graph::SurfaceClasses {
            zones: true,
            ..crate::graph::SurfaceClasses::NONE
        });
        let g = scene.geometry_epoch;
        assert!(!scene.apply_callout_window_rect(20, 1, Rect::new(10.0, 10.0, 500.0, 400.0)));
        assert_eq!(scene.geometry_epoch, g);
        scene.set_owner_hidden(crate::graph::SurfaceClasses::NONE);

        // PID mismatch retires only mismatched PID, preserving fresh anchor on same HWND
        scene
            .publish_callout(
                "b",
                None,
                Some("fresh".into()),
                sample_box(),
                win_anchor(20, 2, r1),
                5_000,
                0,
            )
            .unwrap();
        assert!(scene.apply_callout_window_rect(20, 2, Rect::new(30.0, 30.0, 500.0, 400.0)));
        assert_eq!(scene.active_callouts().len(), 1);
        assert_eq!(scene.active_callouts()[0].publisher_namespace, "b");

        // Expired un-swept callout reports None holding expiry
        clock.advance_us(6_000_000);
        assert_eq!(scene.callout_holding_expires_in_ms("b"), None);
        scene.sweep_callouts();

        // Global cap (12 across sessions) enforced
        for s in 0..2 {
            let ns = format!("s{s}");
            for i in 0..MAX_CALLOUTS_PER_SESSION {
                scene
                    .publish_callout(
                        &ns,
                        None,
                        Some(format!("k{i}")),
                        sample_box(),
                        CalloutAnchor::DisplayPrimary,
                        8_000,
                        0,
                    )
                    .unwrap();
            }
        }
        assert_eq!(
            scene
                .publish_callout(
                    "s2",
                    None,
                    Some("overflow".into()),
                    sample_box(),
                    CalloutAnchor::DisplayPrimary,
                    8_000,
                    0
                )
                .unwrap_err()
                .code,
            "CONTENT_REJECTED"
        );
    }
}
