//! Pure portal presentation: scene nodes, overlay affordances and a PortalSurface.
//! The runtime owns placement, leases and drafts; rendering never builds wire messages.
use crate::tokens::PortalVisualTokens;
use crate::{
    ComposerStatus, InputDeliveryState, OutputKind, PortalError, PortalInputFeedback,
    PortalInputFeedbackState, PortalView, ProjectedPortalPresentation, ProjectionLifecycleState,
    TranscriptUnit,
};
use std::fmt::Write as _;
use tze_hud_config::TimestampGranularity;
use tze_hud_scene::types::{
    HitRegionNode, LifecycleAccent, Node, NodeData, PortalDisplayState, PortalIdentity,
    PortalLifecycleState, PortalPart, PortalPartKind, PortalPeerClass, PortalSurface,
    SolidColorNode, TextColorRun, TextMarkdownNode, TextOverflow,
};
use tze_hud_scene::{Rect, Rgba, SceneId};

const PORTAL_DISCONNECT_MARKER_LINE: &str = "⊘ disconnected — waiting to reconnect";
const PORTAL_EMPTY_READY_LINE: &str = "Ready — waiting for the first message.";
const PORTAL_CONNECTING_LINE: &str = "◌ Connecting… — waiting for the session to come online.";
const PORTAL_UNREAD_DIVIDER_LINE: &str = "─── unread ───";
const PORTAL_ACTIVITY_MARKER_LINE: &str = "⋯ writing";
const PORTAL_STREAMING_CURSOR_GLYPH: &str = " ▍";
const PORTAL_TIMESTAMP_SEPARATOR: &str = " · ";
const WALL_CLOCK_MINUTE_US: u64 = 60_000_000;
pub const PORTAL_ACTIVITY_QUIESCE_WINDOW_US: u64 = 2_000_000;
const MAX_PORTAL_MARKDOWN_BYTES: usize = 16_384;

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Size {
    pub width: f32,
    pub height: f32,
}
pub const DEFAULT_PORTAL_SIZE: Size = Size {
    width: 1440.0,
    height: 1080.0,
};
pub const DEFAULT_COMPACT_SIZE: Size = Size {
    width: 420.0,
    height: 96.0,
};

/// One compact single-line context strip rendered below the portal header.
#[derive(Clone, Debug, PartialEq)]
pub struct ContextPreviewEntry {
    pub speaker: OutputKind,
    pub label: String,
    pub rect: Rect,
    pub quote_rect: Rect,
}

pub struct PortalRender {
    pub root: Node,
    pub children: Vec<Node>,
    pub accent: Option<LifecycleAccent>,
    pub unread: usize,
    pub surface: PortalSurface,
    pub composer: Option<HitRegionNode>,
    pub context_previews: Vec<ContextPreviewEntry>,
    pub output_pane: Rect,
    pub output_content: Rect,
}

pub fn render(
    view: &PortalView,
    tokens: &PortalVisualTokens,
    viewport: Size,
    now_us: u64,
) -> PortalRender {
    let renderer = Renderer { tokens, viewport };
    let (root, children, context_previews) = renderer.portal_node(view, SceneId::new(), now_us);
    let geometry = renderer.geometry();
    let (color, width_px) = if view.connection_degraded {
        (
            Some(tokens.disconnect_badge_color),
            tokens.disconnect_badge_width_px,
        )
    } else {
        (
            view.lifecycle_state
                .map(|s| lifecycle_accent_color(s, tokens)),
            tokens.lifecycle_accent_width_px,
        )
    };
    let accent = color
        .filter(|c| c.a > 0.0 && width_px > 0.0)
        .map(|color| LifecycleAccent { color, width_px });
    let composer = view.interaction_enabled.then(|| HitRegionNode {
        bounds: match view.presentation {
            ProjectedPortalPresentation::Expanded => geometry.input_pane,
            ProjectedPortalPresentation::Collapsed => renderer.bounds(),
        },
        interaction_id: format!("{}-composer", view.portal_id),
        accepts_focus: true,
        accepts_pointer: true,
        accepts_composer_input: true,
        ..Default::default()
    });
    let mut surface = renderer.surface(view);
    if !context_previews.is_empty() {
        let preview_stack_h = geometry.preview.height * context_previews.len() as f32;
        if let Some(part) = surface
            .parts
            .iter_mut()
            .find(|p| p.kind == PortalPartKind::Transcript)
        {
            part.bounds.y += preview_stack_h;
            part.bounds.height = (part.bounds.height - preview_stack_h).max(0.0);
        }
    }
    PortalRender {
        root,
        children,
        accent,
        unread: view.unread_output_count.unwrap_or(0),
        surface,
        composer,
        context_previews,
        output_pane: geometry.output_pane,
        output_content: geometry.output_content,
    }
}

/// Format original Markdown source as an editable CommonMark blockquote,
/// preserving line indentation and UTF-8 verbatim.
pub fn format_quoted_markdown(source: &str) -> String {
    let trimmed = source.trim_end_matches(['\r', '\n']);
    if trimmed.trim().is_empty() {
        return String::new();
    }
    let mut out = String::with_capacity(trimmed.len() + 32);
    for (i, line) in trimmed.split('\n').enumerate() {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if i > 0 {
            out.push('\n');
        }
        if line.is_empty() {
            out.push('>');
        } else {
            out.push_str("> ");
            out.push_str(line);
        }
    }
    out.push_str("\n\n");
    out
}

/// Format a single retained turn for the expanded local latest-turn preview.
pub fn format_turn_preview_markdown(
    speaker: OutputKind,
    turn: &TranscriptUnit,
    timestamps: TimestampGranularity,
) -> String {
    let mut out = String::with_capacity(turn.output_text.len() + 48);
    out.push_str(match speaker {
        OutputKind::Viewer => "**You**",
        OutputKind::Assistant => "**Assistant**",
    });
    if timestamps != TimestampGranularity::Off {
        out.push_str(PORTAL_TIMESTAMP_SEPARATOR);
        push_wall_clock_hhmm(&mut out, turn.appended_at_wall_us);
    }
    out.push('\n');
    out.push_str(&turn.output_text);
    if let Some(fence) = unfinished_fence(&turn.output_text) {
        out.push('\n');
        out.push_str(fence);
    }
    out
}

pub fn solid_node(id: SceneId, color: Rgba, bounds: Rect, radius: Option<f32>) -> Node {
    Node {
        id,
        children: vec![],
        layout: Default::default(),
        data: NodeData::SolidColor(SolidColorNode {
            color,
            bounds,
            radius,
        }),
    }
}

pub fn chrome_text_node(content: String, bounds: Rect, color: Rgba, font_size_px: f32) -> Node {
    Node {
        id: SceneId::new(),
        children: vec![],
        layout: Default::default(),
        data: NodeData::TextMarkdown(TextMarkdownNode {
            content,
            bounds,
            font_size_px,
            font_family: Default::default(),
            alignment: Default::default(),
            color,
            background: None,
            color_runs: Box::default(),
            overflow: TextOverflow::Clip,
        }),
    }
}

struct Renderer<'a> {
    tokens: &'a PortalVisualTokens,
    viewport: Size,
}
#[derive(Clone, Copy)]
struct ExpandedPortalGeometry {
    full: Rect,
    header: Rect,
    input_pane: Rect,
    input_content: Rect,
    output_pane: Rect,
    output_content: Rect,
    divider: Rect,
    preview: Rect,
}

impl Renderer<'_> {
    fn bounds(&self) -> Rect {
        Rect::new(0.0, 0.0, self.viewport.width, self.viewport.height)
    }
    fn surface(&self, state: &PortalView) -> PortalSurface {
        use ProjectionLifecycleState as L;
        let full = self.bounds();
        let part = |kind, bounds| PortalPart {
            kind,
            bounds,
            node: None,
        };
        let mut parts = vec![part(PortalPartKind::Frame, full)];
        match state.presentation {
            ProjectedPortalPresentation::Collapsed => {
                parts.push(part(PortalPartKind::CollapsedCard, full))
            }
            ProjectedPortalPresentation::Expanded => {
                let g = self.geometry();
                parts.extend([
                    part(PortalPartKind::Header, g.header),
                    part(PortalPartKind::Transcript, g.output_pane),
                    part(PortalPartKind::Divider, g.divider),
                ]);
                if state.interaction_enabled {
                    parts.push(part(PortalPartKind::Composer, g.input_pane));
                }
            }
        }
        PortalSurface {
            identity: PortalIdentity {
                session_id: state.portal_id.clone(),
                display_name: state.display_name.clone().unwrap_or_default(),
                peer_class: PortalPeerClass::ResidentLlm,
            },
            lifecycle: match state.lifecycle_state {
                None => PortalLifecycleState::Unspecified,
                Some(L::Active | L::Attached) => PortalLifecycleState::Active,
                Some(L::Degraded | L::HudUnavailable) => PortalLifecycleState::Degraded,
                _ => PortalLifecycleState::Detached,
            },
            display_state: match state.presentation {
                ProjectedPortalPresentation::Expanded => PortalDisplayState::Expanded,
                ProjectedPortalPresentation::Collapsed => PortalDisplayState::Collapsed,
            },
            parts,
        }
    }
    fn geometry(&self) -> ExpandedPortalGeometry {
        let full = self.bounds();
        let header_h = self.tokens.header_height_px.max(0.0).min(full.height);
        let body = (full.height - header_h).max(0.0);
        let inset = self
            .tokens
            .content_inset_px
            .clamp(1.0, (full.width / 4.0).max(1.0));
        let lh = self.tokens.line_height_multiplier.max(1.0);
        let line = self.tokens.composer_font_size_px * lh;
        let hint_line = self.tokens.hint_font_size_px * lh;
        // Keep at least half the body available for reading. The draft wraps
        // into the space above the hint, then the compositor scrolls it locally.
        let input_h = (line * 3.0 + hint_line + inset * 2.0).min(body / 2.0);
        let input_pane = Rect::new(0.0, full.height - input_h, full.width, input_h);
        let gap = self.tokens.section_gap_px.clamp(0.0, body * 0.1);
        let divider = Rect::new(0.0, input_pane.y - gap, full.width, gap);
        let output_pane = Rect::new(0.0, header_h, full.width, (divider.y - header_h).max(0.0));
        let width = (full.width - inset * 2.0).max(0.0);
        let hint_h = hint_line.min((input_h - line - inset).max(0.0));
        let input_content = Rect::new(inset, full.height - hint_h, width, hint_h);
        let output_content = Rect::new(
            inset,
            header_h + inset,
            width,
            (output_pane.height - 2.0 * inset).max(0.0),
        );
        let preview_h = (self.tokens.hint_font_size_px * lh + inset * 0.5).max(hint_line);
        ExpandedPortalGeometry {
            full,
            header: Rect::new(0.0, 0.0, full.width, header_h),
            input_pane,
            input_content,
            output_pane,
            output_content,
            divider,
            preview: Rect::new(0.0, header_h, full.width, preview_h),
        }
    }
    fn portal_node(
        &self,
        state: &PortalView,
        root_id: SceneId,
        now_wall_us: u64,
    ) -> (Node, Vec<Node>, Vec<ContextPreviewEntry>) {
        if state.presentation == ProjectedPortalPresentation::Collapsed {
            return (
                self.portal_text_node(state, root_id, now_wall_us),
                Vec::new(),
                Vec::new(),
            );
        }

        let geometry = self.geometry();
        let mut transcript = self.portal_text_node(state, SceneId::new(), now_wall_us);
        if let NodeData::TextMarkdown(text) = &mut transcript.data {
            text.bounds = geometry.output_content;
            text.overflow = TextOverflow::Clip;
            // The pane owns its backdrop; a zero-alpha REPLACE quad erases it.
            text.background = None;
        }

        let mut frame_color = self.tokens.frame_background;
        frame_color.a *= self.tokens.frame_opacity.clamp(0.0, 1.0);
        let (header_background, output_background) = if state.connection_degraded {
            (
                self.tokens.transcript_dim_background,
                self.tokens.transcript_dim_background,
            )
        } else {
            (frame_color, self.tokens.transcript_background)
        };
        // The preview strips sit on the part boundary, outside the scrolled
        // document. They never receive transcript link, selection or wheel hits.
        let previews = context_previews(
            state,
            geometry,
            self.tokens.transcript_font_size_px,
            self.tokens.line_height_multiplier,
        );
        let preview_stack_h = geometry.preview.height * previews.len() as f32;
        if preview_stack_h > 0.0
            && let NodeData::TextMarkdown(text) = &mut transcript.data
        {
            text.bounds.y += preview_stack_h;
            text.bounds.height = (text.bounds.height - preview_stack_h).max(0.0);
        }
        let title = state.display_name.as_deref().unwrap_or("Conversation");
        let mut header_title = match state.lifecycle_state.and_then(lifecycle_status_label) {
            Some(label) if !state.connection_degraded => format!("{title} · {label}"),
            _ => title.to_string(),
        };
        if let Some(count) = state.unread_output_count.filter(|&n| n > 0) {
            let _ = write!(header_title, " · {count} unread");
        }
        if awaiting_reply(state) {
            header_title.push_str(" · awaiting reply");
        } else if agent_activity_active(state, now_wall_us) {
            header_title.push_str(" · ");
            header_title.push_str(PORTAL_ACTIVITY_MARKER_LINE);
        }
        if state.connection_degraded {
            header_title.push_str(" · ");
            header_title.push_str(PORTAL_DISCONNECT_MARKER_LINE);
        }

        let pane = |color, bounds| solid_node(SceneId::new(), color, bounds, Some(0.0));
        let mut root = solid_node(
            root_id,
            frame_color,
            geometry.full,
            Some(self.tokens.frame_radius_px),
        );
        let t = self.tokens;
        let transcript_pane = Rect::new(
            geometry.output_pane.x,
            geometry.output_pane.y + preview_stack_h,
            geometry.output_pane.width,
            (geometry.output_pane.height - preview_stack_h).max(0.0),
        );
        let mut children = vec![
            pane(header_background, geometry.header),
            chrome_text_node(
                header_title,
                geometry.header,
                t.header_text_color,
                t.header_font_size_px,
            ),
            pane(t.composer_background, geometry.input_pane),
            chrome_text_node(
                composer_line(state),
                geometry.input_content,
                t.muted_text_color,
                t.hint_font_size_px,
            ),
            pane(output_background, transcript_pane),
            transcript,
            solid_node(SceneId::new(), t.divider_color, geometry.divider, Some(0.0)),
        ];
        let mut preview_entries = Vec::with_capacity(previews.len());
        let hairline = t.px_scale.round().max(1.0);
        let inset = t
            .content_inset_px
            .clamp(1.0, (geometry.preview.width / 4.0).max(1.0));
        let quote_w = (t.hint_font_size_px * 4.2)
            .max(40.0 * t.px_scale.max(0.5))
            .min(geometry.preview.width * 0.25);
        for (i, (speaker, line)) in previews.into_iter().enumerate() {
            let p = Rect::new(
                geometry.preview.x,
                geometry.preview.y + i as f32 * geometry.preview.height,
                geometry.preview.width,
                geometry.preview.height,
            );
            let quote_rect = Rect::new(
                (p.x + p.width - inset - quote_w).max(p.x),
                p.y,
                quote_w.min(p.width),
                (p.height - hairline).max(1.0),
            );
            let open_rect = Rect::new(
                p.x,
                p.y,
                (quote_rect.x - p.x).max(0.0),
                (p.height - hairline).max(1.0),
            );
            children.push(pane(t.surface_container_low, p));
            children.push(pane(
                t.outline_variant_color,
                Rect::new(p.x, p.y + p.height - hairline, p.width, hairline),
            ));
            let label_w = (quote_rect.x - (p.x + inset) - inset * 0.5).max(1.0);
            let mut label = chrome_text_node(
                line.clone(),
                Rect::new(p.x + inset, p.y, label_w, (p.height - hairline).max(1.0)),
                t.muted_text_color,
                t.hint_font_size_px,
            );
            if let NodeData::TextMarkdown(tm) = &mut label.data {
                tm.overflow = TextOverflow::Ellipsis;
            }
            children.push(label);
            let mut quote_label = chrome_text_node(
                "Quote".into(),
                quote_rect,
                t.primary_color,
                t.hint_font_size_px,
            );
            if let NodeData::TextMarkdown(tm) = &mut quote_label.data {
                tm.alignment = tze_hud_scene::TextAlign::Center;
                tm.overflow = TextOverflow::Clip;
            }
            children.push(quote_label);
            preview_entries.push(ContextPreviewEntry {
                speaker,
                label: line,
                rect: open_rect,
                quote_rect,
            });
        }
        root.children = children.iter().map(|node| node.id).collect();
        (root, children, preview_entries)
    }
    fn portal_text_node(&self, state: &PortalView, id: SceneId, now_wall_us: u64) -> Node {
        let (mut color, mut background, font_size_px) = match state.presentation {
            ProjectedPortalPresentation::Expanded => (
                self.tokens.transcript_text_color,
                self.tokens.transcript_background,
                self.tokens.transcript_font_size_px,
            ),
            ProjectedPortalPresentation::Collapsed => (
                self.tokens.collapsed_text_color,
                self.tokens.collapsed_background,
                self.tokens.collapsed_font_size_px,
            ),
        };
        if state.connection_degraded && state.presentation == ProjectedPortalPresentation::Expanded
        {
            color = self.tokens.transcript_dim_text_color;
            background = self.tokens.transcript_dim_background;
        }
        let content = match state.presentation {
            ProjectedPortalPresentation::Expanded => {
                output_markdown(state, now_wall_us, self.tokens.timestamp_granularity)
            }
            ProjectedPortalPresentation::Collapsed => collapsed_markdown(state),
        };
        let color_runs = marker_runs(state, self.tokens, now_wall_us, content.len());
        Node {
            id,
            children: vec![],
            layout: Default::default(),
            data: NodeData::TextMarkdown(TextMarkdownNode {
                content,
                bounds: self.bounds(),
                font_size_px,
                font_family: Default::default(),
                alignment: Default::default(),
                color,
                background: Some(background),
                color_runs,
                overflow: TextOverflow::Ellipsis,
            }),
        }
    }
}
fn push_wall_clock_hhmm(out: &mut String, us: u64) {
    let s = (us / 1_000_000) % 86_400;
    let _ = write!(out, "{:02}:{:02} UTC", s / 3_600, (s % 3_600) / 60);
}
#[cfg(test)]
fn format_wall_clock_arrival_hhmm(us: u64) -> String {
    let mut out = String::with_capacity(9);
    push_wall_clock_hhmm(&mut out, us);
    out
}
fn agent_activity_active(state: &PortalView, now_wall_us: u64) -> bool {
    agent_activity_clear_deadline_us(state).is_some_and(|deadline| now_wall_us <= deadline)
}

pub fn agent_activity_clear_deadline_us(state: &PortalView) -> Option<u64> {
    if state.presentation != ProjectedPortalPresentation::Expanded
        || state.connection_degraded
        || !state.has_ever_connected
    {
        return None;
    }
    latest_turn(state).and_then(|unit| {
        (unit.output_kind != OutputKind::Viewer && !unit.expects_reply).then(|| {
            unit.appended_at_wall_us
                .saturating_add(PORTAL_ACTIVITY_QUIESCE_WINDOW_US)
        })
    })
}

fn output_markdown(state: &PortalView, now_us: u64, timestamps: TimestampGranularity) -> String {
    if state.visible_transcript.is_empty() && state.input_history.is_empty() {
        return if state.has_ever_connected {
            PORTAL_EMPTY_READY_LINE
        } else {
            PORTAL_CONNECTING_LINE
        }
        .into();
    }
    let mut content = transcript_markdown(state, timestamps, Some(MAX_PORTAL_MARKDOWN_BYTES));
    if agent_activity_active(state, now_us) {
        if content.trim_end().ends_with("```") || content.trim_end().ends_with("~~~") {
            content.push('\n');
        }
        content.push_str(PORTAL_STREAMING_CURSOR_GLYPH);
    }
    if content.len() > MAX_PORTAL_MARKDOWN_BYTES {
        let mut cut = content.len() - MAX_PORTAL_MARKDOWN_BYTES;
        while !content.is_char_boundary(cut) {
            cut += 1;
        }
        return content[cut..].to_owned();
    }
    content
}
fn collapsed_markdown(state: &PortalView) -> String {
    let title = state.display_name.as_deref().unwrap_or("Conversation");
    let mut result = format!("**{title}**\n`{}` · Collapsed · Ambient", state.portal_id);
    if let Some(count) = state.unread_output_count.filter(|&n| n > 0) {
        let _ = write!(result, "\n{count} unread");
    }
    if awaiting_reply(state) {
        result.push_str("\n? awaiting reply");
    }
    if state.latest_viewer_delivery_state == Some(InputDeliveryState::Delivered) {
        result.push_str("\n✓✓ delivered");
    }
    if state.connection_degraded {
        let _ = write!(result, "\n{PORTAL_DISCONNECT_MARKER_LINE}");
    }
    if let Some(lifecycle) = state.lifecycle_state
        && let Some(label) = lifecycle_status_label(lifecycle)
    {
        let _ = write!(result, "\nstatus: {} {label}", lifecycle_glyph(lifecycle));
    }
    if let Some(note) = &state.status_text {
        let _ = write!(result, "\nnote: {note}");
    }
    let preview = state
        .visible_transcript
        .last()
        .map_or("No messages yet", |u| u.output_text.as_str());
    let _ = write!(result, "\n{}", clamp_one_line(preview, 160));
    let tail_start = result.len();
    if let Some(pending) = state.pending_input_count {
        let _ = write!(result, "\npending HUD input: {pending}");
    }
    if let Some(feedback) = &state.last_input_feedback {
        let _ = write!(result, "\n{}", composer_feedback_line(feedback));
    }
    if result.len() > MAX_PORTAL_MARKDOWN_BYTES {
        let tail = result.split_off(tail_start);
        let head_budget = MAX_PORTAL_MARKDOWN_BYTES.saturating_sub(tail.len());
        result.truncate(clamp_utf8(&result, head_budget).len());
        result.push_str(&tail);
    }
    result
}
fn composer_line(state: &PortalView) -> String {
    if !state.interaction_enabled {
        return "Disconnected · Replies paused".into();
    }
    if let Some(fb) = state
        .last_input_feedback
        .as_ref()
        .filter(|f| f.feedback_state == PortalInputFeedbackState::Rejected)
    {
        return composer_feedback_line(fb);
    }
    if state.composer == ComposerStatus::AtCapacity {
        return "Message limit reached".into();
    }
    match state.latest_viewer_delivery_state {
        Some(InputDeliveryState::Delivered) => return "Delivered".into(),
        Some(InputDeliveryState::Polled) => return "Sent · awaiting ack".into(),
        None => {}
    }
    if let Some(pending) = state.pending_input_count.filter(|n| *n > 0) {
        return format!("Queued · {pending}");
    }
    if state.composer == ComposerStatus::Composing {
        "Enter to send · Shift+Enter for a new line".into()
    } else {
        "Alt+I to reply · Enter to send · Shift+Enter for a new line".into()
    }
}

fn composer_feedback_line(feedback: &PortalInputFeedback) -> String {
    match feedback.feedback_state {
        PortalInputFeedbackState::Accepted => "✓ sent".into(),
        PortalInputFeedbackState::Rejected => match feedback.error_code {
            Some(PortalError::NotHeld) => "⚠ not sent — the agent is disconnected".into(),
            Some(PortalError::QueueFull) => {
                "⚠ not sent — too many replies waiting — try again shortly".into()
            }
            Some(PortalError::TooLarge { limit }) => {
                format!(
                    "⚠ not sent — message too long (max {} KB)",
                    (limit / 1024).max(1)
                )
            }
            _ => format!(
                "⚠ not sent — {}",
                clamp_one_line(&feedback.status_summary, 160)
            ),
        },
    }
}
// Zero-width markers carry semantic theme metadata without overriding the
// Markdown spans. The streaming cursor is anchored at the final UTF-8 boundary.
fn marker_runs(
    state: &PortalView,
    tokens: &PortalVisualTokens,
    now_us: u64,
    content_len: usize,
) -> Box<[TextColorRun]> {
    let expanded = state.presentation == ProjectedPortalPresentation::Expanded;
    let empty = state.visible_transcript.is_empty() && state.input_history.is_empty();
    let mut runs = Vec::new();
    let mut push = |cond, color, offset| {
        if cond {
            runs.push(TextColorRun {
                start_byte: offset,
                end_byte: offset,
                color,
            });
        }
    };
    push(state.connection_degraded, tokens.stale_marker_color, 0);
    if let Some(lifecycle) = state.lifecycle_state {
        push(true, lifecycle_accent_color(lifecycle, tokens), 0);
    }
    push(
        state.unread_output_count.unwrap_or(0) > 0,
        tokens.unread_indicator_color,
        0,
    );
    push(
        expanded && unread_divider_boundary(state).is_some(),
        tokens.unread_divider_color,
        0,
    );
    push(awaiting_reply(state), tokens.awaiting_reply_color, 0);
    push(
        expanded && empty,
        if state.has_ever_connected {
            tokens.empty_state_color
        } else {
            tokens.connecting_marker_color
        },
        0,
    );
    if agent_activity_active(state, now_us) {
        push(true, tokens.activity_cue_color, 0);
        if let Ok(end) = u32::try_from(content_len) {
            push(true, tokens.streaming_cursor_color, end);
        }
    }
    push(
        state.latest_viewer_delivery_state == Some(InputDeliveryState::Delivered),
        tokens.delivery_delivered_color,
        0,
    );
    push(
        expanded && !empty && tokens.timestamp_granularity != TimestampGranularity::Off,
        tokens.timestamp_color,
        0,
    );
    runs.into_boxed_slice()
}

fn unread_divider_boundary(state: &PortalView) -> Option<usize> {
    let count = state.visible_unread_output_count.filter(|&c| c > 0)?;
    state
        .visible_transcript
        .iter()
        .enumerate()
        .rev()
        .filter(|(_, u)| u.output_kind != OutputKind::Viewer)
        .take(count)
        .last()
        .map(|(i, _)| i)
}

fn latest_turn(state: &PortalView) -> Option<&TranscriptUnit> {
    match (state.visible_transcript.last(), state.input_history.last()) {
        (Some(a), Some(b)) => Some(if b.sequence >= a.sequence { b } else { a }),
        (a, b) => a.or(b),
    }
}
fn awaiting_reply(state: &PortalView) -> bool {
    latest_turn(state).is_some_and(|unit| unit.expects_reply)
}

fn lifecycle_status_label(lifecycle: ProjectionLifecycleState) -> Option<&'static str> {
    match lifecycle {
        ProjectionLifecycleState::Active | ProjectionLifecycleState::Attached => None,
        ProjectionLifecycleState::Degraded | ProjectionLifecycleState::HudUnavailable => {
            Some("offline")
        }
        ProjectionLifecycleState::Detached
        | ProjectionLifecycleState::CleanupPending
        | ProjectionLifecycleState::Expired => Some("ended"),
    }
}

fn lifecycle_glyph(lifecycle: ProjectionLifecycleState) -> char {
    use ProjectionLifecycleState as L;
    match lifecycle {
        L::Active => '◆',
        L::Attached => '◇',
        L::Degraded | L::HudUnavailable => '◈',
        L::Detached | L::CleanupPending | L::Expired => '○',
    }
}

fn lifecycle_accent_color(lifecycle: ProjectionLifecycleState, t: &PortalVisualTokens) -> Rgba {
    use ProjectionLifecycleState as L;
    match lifecycle {
        L::Active => t.lifecycle_active_color,
        L::Attached => t.lifecycle_attached_color,
        L::Degraded | L::HudUnavailable => t.lifecycle_attention_color,
        L::Detached | L::CleanupPending | L::Expired => t.lifecycle_inactive_color,
    }
}

/// Keep short, fixed reminders of the latest turn per speaker whenever it no
/// longer fits in view (scrolled up, outside the 16 KiB render window, or when
/// the latest exchange alone exceeds the viewport). Both speakers can appear.
fn context_previews(
    state: &PortalView,
    geometry: ExpandedPortalGeometry,
    font: f32,
    line_height_multiplier: f32,
) -> Vec<(OutputKind, String)> {
    let bounds = geometry.output_content;
    if bounds.height < geometry.preview.height * 3.0 {
        return Vec::new();
    }
    let assistant = state
        .latest_assistant_turn
        .as_ref()
        .or_else(|| state.visible_transcript.last());
    let viewer = state
        .latest_viewer_turn
        .as_ref()
        .or_else(|| state.input_history.last());
    let first_line = |speaker: OutputKind, turn: &TranscriptUnit| -> Option<(OutputKind, String)> {
        let first = turn
            .output_text
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty())?;
        let prefix = match speaker {
            OutputKind::Viewer => "You",
            OutputKind::Assistant => "Assistant",
        };
        Some((speaker, format!("{prefix} · {}", clamp_utf8(first, 240))))
    };
    let max_strips = if bounds.height >= geometry.preview.height * 5.0 {
        2
    } else {
        1
    };

    if state.scrolled_up {
        let mut pairs: Vec<(&TranscriptUnit, OutputKind)> = Vec::with_capacity(2);
        if let Some(u) = viewer {
            pairs.push((u, OutputKind::Viewer));
        }
        if let Some(u) = assistant {
            pairs.push((u, OutputKind::Assistant));
        }
        pairs.sort_by_key(|(u, _)| u.sequence);
        let mut out: Vec<(OutputKind, String)> = pairs
            .into_iter()
            .filter_map(|(u, speaker)| first_line(speaker, u))
            .collect();
        if out.len() > max_strips {
            out.drain(..out.len() - max_strips);
        }
        return out;
    }

    let (Some(assistant), Some(viewer)) = (assistant, viewer) else {
        return Vec::new();
    };
    let columns = (bounds.width / (font * 0.6)).max(1.0) as usize;
    let rows = [viewer, assistant]
        .iter()
        .flat_map(|turn| turn.output_text.lines())
        .map(|line| line.chars().count().max(1).div_ceil(columns))
        .sum::<usize>();
    let overflows = (rows + 3) as f32 * font * line_height_multiplier.max(1.0) > bounds.height;
    let rendered = rendered_transcript_units(state, Some(MAX_PORTAL_MARKDOWN_BYTES));
    let viewer_outside_window = !rendered.iter().any(|u| u.sequence == viewer.sequence);
    let assistant_outside_window = !rendered.iter().any(|u| u.sequence == assistant.sequence);
    let mut pairs: Vec<(&TranscriptUnit, OutputKind)> = Vec::with_capacity(2);
    if viewer_outside_window || (overflows && viewer.sequence < assistant.sequence) {
        pairs.push((viewer, OutputKind::Viewer));
    }
    if assistant_outside_window || (overflows && assistant.sequence <= viewer.sequence) {
        pairs.push((assistant, OutputKind::Assistant));
    }
    pairs.sort_by_key(|(u, _)| u.sequence);
    let mut out: Vec<(OutputKind, String)> = pairs
        .into_iter()
        .filter_map(|(u, speaker)| first_line(speaker, u))
        .collect();
    if out.len() > max_strips {
        out.drain(..out.len() - max_strips);
    }
    out
}

// A partial stream must not style subsequent turns as code. Match the
// compositor's line-based backtick and tilde fences in the render copy only.
fn unfinished_fence(text: &str) -> Option<&str> {
    let mut open: Option<&str> = None;
    for line in text.lines() {
        let s = line.trim_start();
        let b = s.as_bytes();
        if b.len() < 3 || !matches!(b[0], b'`' | b'~') || b[1] != b[0] || b[2] != b[0] {
            continue;
        }
        let trimmed = s.trim_end();
        let len = trimmed.bytes().take_while(|&c| c == b[0]).count();
        if let Some(fence) = open {
            if len == trimmed.len() && trimmed.starts_with(fence) {
                open = None;
            }
        } else {
            open = Some(&trimmed[..len]);
        }
    }
    open
}

#[cfg(test)]
fn visible_transcript_markdown(state: &PortalView, timestamps: TimestampGranularity) -> String {
    transcript_markdown(state, timestamps, None)
}

fn visible_window_start(units: &[(&TranscriptUnit, bool)], max_bytes: Option<usize>) -> usize {
    let mut start = 0;
    let mut raw_bytes = 0;
    for i in (0..units.len()).rev() {
        raw_bytes += units[i].0.output_text.len() + if i > 0 { 5 } else { 0 };
        if max_bytes.is_some_and(|cap| raw_bytes >= cap) {
            start = i;
            break;
        }
    }
    start
}

fn rendered_transcript_units(state: &PortalView, max_bytes: Option<usize>) -> Vec<&TranscriptUnit> {
    let mut units: Vec<_> = state
        .visible_transcript
        .iter()
        .chain(state.input_history.iter())
        .map(|u| (u, false))
        .collect();
    if !units.is_sorted_by_key(|(u, _)| u.sequence) {
        units.sort_by_key(|(u, _)| u.sequence);
    }
    let start = visible_window_start(&units, max_bytes);
    units[start..].iter().map(|(u, _)| *u).collect()
}

fn transcript_markdown(
    state: &PortalView,
    timestamps: TimestampGranularity,
    max_bytes: Option<usize>,
) -> String {
    // Both histories share the hub's sequence. In-place revisions change
    // the time, never the sequence or position relative to local replies.
    let unread = unread_divider_boundary(state);
    let has_input = !state.input_history.is_empty();
    let mut units: Vec<_> = state
        .visible_transcript
        .iter()
        .enumerate()
        .map(|(i, u)| (u, unread == Some(i)))
        .chain(state.input_history.iter().map(|u| (u, false)))
        .collect();
    if !units.is_sorted_by_key(|(u, _)| u.sequence) {
        units.sort_by_key(|(u, _)| u.sequence);
    }
    let start = visible_window_start(&units, max_bytes);
    let raw_bytes: usize = units[start..]
        .iter()
        .map(|(u, _)| u.output_text.len() + 5)
        .sum();
    let mut result = String::with_capacity(raw_bytes + (units.len() - start) * 32 + 8);
    let mut last_stamped_minute =
        (start > 0).then(|| units[start - 1].0.appended_at_wall_us / WALL_CLOCK_MINUTE_US);
    for (offset, &(unit, is_unread_boundary)) in units[start..].iter().enumerate() {
        let index = start + offset;
        if index > 0 {
            result.push_str("\n---\n");
        }
        if is_unread_boundary {
            result.push_str(PORTAL_UNREAD_DIVIDER_LINE);
            result.push('\n');
        }
        let minute_bucket = unit.appended_at_wall_us / WALL_CLOCK_MINUTE_US;
        let show_stamp = match timestamps {
            TimestampGranularity::Off => false,
            TimestampGranularity::PerTurn => true,
            TimestampGranularity::Grouped => last_stamped_minute != Some(minute_bucket),
        };
        if has_input {
            result.push_str(match unit.output_kind {
                OutputKind::Viewer => "**You**",
                OutputKind::Assistant => "**Assistant**",
            });
            if show_stamp {
                result.push_str(PORTAL_TIMESTAMP_SEPARATOR);
            }
        }
        if show_stamp {
            push_wall_clock_hhmm(&mut result, unit.appended_at_wall_us);
            last_stamped_minute = Some(minute_bucket);
        }
        if has_input || show_stamp {
            result.push('\n');
        }
        result.push_str(&unit.output_text);
        if index + 1 < units.len()
            && let Some(fence) = unfinished_fence(&unit.output_text)
        {
            result.push('\n');
            result.push_str(fence);
        }
    }
    result
}

fn clamp_one_line(text: &str, max_bytes: usize) -> &str {
    clamp_utf8(text.lines().next().unwrap_or_default(), max_bytes)
}

fn clamp_utf8(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut cut = max_bytes;
    while cut > 0 && !text.is_char_boundary(cut) {
        cut -= 1;
    }
    &text[..cut]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::render_goldens::{unit, view};

    #[test]
    fn agent_activity_clear_deadline_matches_active_predicate() {
        let mut state = view();
        state.visible_transcript = vec![unit("hello", 1_000_000)];
        let due = 1_000_000 + PORTAL_ACTIVITY_QUIESCE_WINDOW_US;
        assert_eq!(agent_activity_clear_deadline_us(&state), Some(due));
        assert!(agent_activity_active(&state, due));
        assert!(!agent_activity_active(&state, due + 1));
        for mode in 0..5 {
            let mut nonwriting = state.clone();
            match mode {
                0 => nonwriting.connection_degraded = true,
                1 => nonwriting.has_ever_connected = false,
                2 => nonwriting.presentation = ProjectedPortalPresentation::Collapsed,
                3 => nonwriting.visible_transcript[0].expects_reply = true,
                _ => nonwriting.visible_transcript[0].output_kind = OutputKind::Viewer,
            }
            assert_eq!(agent_activity_clear_deadline_us(&nonwriting), None);
        }
    }

    #[test]
    fn lifecycle_state_drives_distinct_token_accent_runs() {
        let tokens = PortalVisualTokens::default();
        for (lifecycle, glyph, color) in [
            (
                ProjectionLifecycleState::Active,
                '◆',
                tokens.lifecycle_active_color,
            ),
            (
                ProjectionLifecycleState::Attached,
                '◇',
                tokens.lifecycle_attached_color,
            ),
            (
                ProjectionLifecycleState::Degraded,
                '◈',
                tokens.lifecycle_attention_color,
            ),
            (
                ProjectionLifecycleState::HudUnavailable,
                '◈',
                tokens.lifecycle_attention_color,
            ),
            (
                ProjectionLifecycleState::Detached,
                '○',
                tokens.lifecycle_inactive_color,
            ),
            (
                ProjectionLifecycleState::CleanupPending,
                '○',
                tokens.lifecycle_inactive_color,
            ),
            (
                ProjectionLifecycleState::Expired,
                '○',
                tokens.lifecycle_inactive_color,
            ),
        ] {
            let mut state = view();
            state.lifecycle_state = Some(lifecycle);
            let rendered = render(&state, &tokens, DEFAULT_PORTAL_SIZE, 0);
            assert_eq!(rendered.accent.unwrap().color, color);
            assert_eq!(
                marker_runs(&state, &tokens, 0, 0).as_ref(),
                [
                    TextColorRun {
                        start_byte: 0,
                        end_byte: 0,
                        color
                    },
                    TextColorRun {
                        start_byte: 0,
                        end_byte: 0,
                        color: tokens.empty_state_color,
                    }
                ]
            );
            state.presentation = ProjectedPortalPresentation::Collapsed;
            let md = collapsed_markdown(&state);
            match lifecycle_status_label(lifecycle) {
                Some(label) => assert!(md.contains(&format!("status: {glyph} {label}")), "{md}"),
                None => assert!(!md.contains(&format!("{lifecycle:?}")), "{md}"),
            }
        }
    }

    #[test]
    fn unread_divider_boundary_uses_visible_count_not_aggregate() {
        let mut state = view();
        state.visible_transcript = vec![unit("old", 0), unit("new", 0), unit("reply", 0)];
        state.visible_transcript[2].output_kind = OutputKind::Viewer;
        state.unread_output_count = Some(20);
        for (count, expected) in [(0, None), (1, Some(1)), (2, Some(0)), (50, Some(0))] {
            state.visible_unread_output_count = Some(count);
            assert_eq!(unread_divider_boundary(&state), expected);
            let output = output_markdown(&state, 10_000_000, TimestampGranularity::Off);
            assert_eq!(
                output.matches(PORTAL_UNREAD_DIVIDER_LINE).count(),
                usize::from(expected.is_some())
            );
        }
        state.visible_transcript = vec![unit("reply", 0)];
        state.visible_transcript[0].output_kind = OutputKind::Viewer;
        assert_eq!(unread_divider_boundary(&state), None);
    }

    #[test]
    fn grouped_granularity_coalesces_consecutive_same_minute_turns() {
        let mut state = view();
        state.visible_transcript = vec![unit("a", 0), unit("b", 30_000_000), unit("c", 90_000_000)];
        assert_eq!(
            visible_transcript_markdown(&state, TimestampGranularity::Grouped),
            "00:00 UTC\na\n---\nb\n---\n00:01 UTC\nc"
        );
        assert_eq!(
            visible_transcript_markdown(&state, TimestampGranularity::PerTurn),
            "00:00 UTC\na\n---\n00:00 UTC\nb\n---\n00:01 UTC\nc"
        );
        assert_eq!(
            visible_transcript_markdown(&state, TimestampGranularity::Off),
            "a\n---\nb\n---\nc"
        );
        assert_eq!(
            format_wall_clock_arrival_hhmm((13 * 3600 + 45 * 60 + 59) * 1_000_000 + 999_999),
            "13:45 UTC"
        );
        state.visible_transcript = vec![unit("it is really 23:59", 0)];
        assert_eq!(
            visible_transcript_markdown(&state, TimestampGranularity::PerTurn),
            "00:00 UTC\nit is really 23:59"
        );
    }

    #[test]
    fn portal_output_markdown_keeps_newest_turn_when_formatting_exceeds_wire_cap() {
        use crate::{PortalHub, PortalKey, Publish};

        // Admission and rendering must agree for one accepted unit, including
        // a multibyte tail beyond the former private 4 KiB rendering limit.
        for bytes in [4_097, 16_384] {
            for fill in ["x", "界"] {
                let tail = "TAIL 日本語";
                let prefix_bytes = bytes - tail.len();
                let text = format!(
                    "{}{}{tail}",
                    fill.repeat(prefix_bytes / fill.len()),
                    "x".repeat(prefix_bytes % fill.len())
                );
                assert_eq!(text.len(), bytes);
                let mut hub = PortalHub::default();
                let key = PortalKey::new("accepted-output", "main");
                hub.publish(
                    &key,
                    Publish {
                        text: Some(text.clone()),
                        ..Default::default()
                    },
                    1,
                )
                .unwrap();
                let mut state = view();
                state.visible_transcript = hub
                    .get(&key)
                    .unwrap()
                    .visible_transcript(hub.limits().visible_bytes)
                    .map(|u| unit(&u.text, u.at_us))
                    .collect();
                let settled_at = 1 + PORTAL_ACTIVITY_QUIESCE_WINDOW_US + 1;
                let settled = output_markdown(&state, settled_at, TimestampGranularity::Off);
                assert!(
                    settled.ends_with(tail),
                    "accepted {bytes}-byte output lost its tail"
                );
                assert_eq!(settled, text);
                let rendered = render(
                    &state,
                    &PortalVisualTokens::default(),
                    DEFAULT_PORTAL_SIZE,
                    settled_at,
                );
                assert!(rendered.children.iter().any(
                    |node| matches!(&node.data, NodeData::TextMarkdown(markdown) if markdown.content == text)
                ));
                // Decorations may trim the oldest bytes of the same bounded
                // rolling window, but never the newest accepted output tail.
                let streaming = output_markdown(&state, 1, TimestampGranularity::PerTurn);
                assert!(streaming.len() <= MAX_PORTAL_MARKDOWN_BYTES);
                assert!(streaming.ends_with(&format!("{tail}{PORTAL_STREAMING_CURSOR_GLYPH}")));
            }
        }

        let mut state = view();
        state.visible_transcript = (0..8).map(|_| unit(&"é".repeat(2048), 0)).collect();
        state.visible_transcript.push(unit("newest tail 日本語", 1));
        let content = output_markdown(&state, 1, TimestampGranularity::PerTurn);
        assert!(content.len() <= MAX_PORTAL_MARKDOWN_BYTES);
        assert!(content.ends_with("newest tail 日本語 ▍"));
        let tokens = PortalVisualTokens {
            streaming_cursor_color: Rgba::WHITE,
            ..Default::default()
        };
        let runs = marker_runs(&state, &tokens, 1, content.len());
        let cursor = runs.iter().find(|run| run.start_byte > 0).unwrap();
        assert_eq!(cursor.color, Rgba::WHITE);
        assert_eq!(cursor.start_byte, content.len() as u32);
        assert_eq!(cursor.end_byte, cursor.start_byte);
        assert!(content.is_char_boundary(cursor.start_byte as usize));
    }

    #[test]
    fn echo_is_in_sequence_and_not_repeated_in_the_composer() {
        let mut state = view();
        let mut reply = unit("Hello", 30);
        reply.sequence = 2;
        reply.output_kind = OutputKind::Viewer;
        state.input_history.push(reply);
        let mut answer = unit("Welcome", 40);
        answer.sequence = 3;
        state.visible_transcript = vec![unit("Revised", 50), answer];
        state.visible_unread_output_count = Some(1);
        assert_eq!(
            visible_transcript_markdown(&state, TimestampGranularity::Off),
            "**Assistant**\nRevised\n---\n**You**\nHello\n---\n─── unread ───\n**Assistant**\nWelcome"
        );
        assert!(!composer_line(&state).contains("Hello"));
        state.visible_transcript.pop();
        assert_eq!(agent_activity_clear_deadline_us(&state), None);
        state.composer = ComposerStatus::AtCapacity;
        assert_eq!(composer_line(&state), "Message limit reached");
    }

    #[test]
    fn partial_code_cannot_capture_the_next_reply() {
        let mut state = view();
        state.input_history.push(TranscriptUnit {
            sequence: 2,
            output_kind: OutputKind::Viewer,
            ..unit("**Next**", 30)
        });
        for marker in ["```", "~~~~"] {
            let partial = format!("{marker}python\npass");
            state.visible_transcript = vec![unit(&partial, 20)];
            let text = visible_transcript_markdown(&state, TimestampGranularity::Off);
            assert!(text.ends_with(&format!("{partial}\n{marker}\n---\n**You**\n**Next**")));
            assert_eq!(state.visible_transcript[0].output_text, partial);
            assert_eq!(unfinished_fence(&format!("{partial}\n{marker} ")), None);
        }
    }

    #[test]
    fn context_stays_above_the_document_when_either_side_fills_the_view() {
        let tokens = PortalVisualTokens::default();
        let renderer = Renderer {
            tokens: &tokens,
            viewport: DEFAULT_PORTAL_SIZE,
        };
        let geometry = renderer.geometry();
        let mut state = view();
        state.visible_transcript.push(unit("Question", 10));
        state.input_history.push(TranscriptUnit {
            sequence: 2,
            output_kind: OutputKind::Viewer,
            ..unit("Answer", 20)
        });
        assert!(
            context_previews(
                &state,
                geometry,
                tokens.transcript_font_size_px,
                tokens.line_height_multiplier,
            )
            .is_empty()
        );
        for expected in ["Assistant · Question", "You · Answer"] {
            if expected.starts_with("Assistant") {
                state.input_history[0]
                    .output_text
                    .push_str(&"\nreply".repeat(100));
            } else {
                state.input_history[0].output_text = "Answer".into();
                state.visible_transcript.push(TranscriptUnit {
                    sequence: 3,
                    ..unit(&"row\n".repeat(100), 30)
                });
            }
            let tree = render(&state, &tokens, DEFAULT_PORTAL_SIZE, 40);
            assert!(tree.children.iter().any(|node| matches!(&node.data,
                NodeData::TextMarkdown(text) if text.content == expected && text.overflow == TextOverflow::Ellipsis && text.bounds.y >= geometry.output_pane.y)));
            assert!(tree.children.iter().any(|node| matches!(&node.data,
                NodeData::TextMarkdown(text) if text.content.contains("**You**") && text.bounds.y >= geometry.preview.y + geometry.preview.height && text.bounds.is_within(&geometry.output_pane))));
        }
    }

    #[test]
    fn delivered_cue_is_absent_until_input_is_delivered() {
        let mut state = view();
        let tokens = PortalVisualTokens::default();
        state.lifecycle_state = None;
        state.presentation = ProjectedPortalPresentation::Collapsed;
        assert!(marker_runs(&state, &tokens, 0, 0).is_empty());
        state.latest_viewer_delivery_state = Some(InputDeliveryState::Delivered);
        assert_eq!(
            marker_runs(&state, &tokens, 0, 0).as_ref(),
            [TextColorRun {
                start_byte: 0,
                end_byte: 0,
                color: tokens.delivery_delivered_color
            }]
        );
        assert!(collapsed_markdown(&state).contains("✓✓ delivered"));
    }

    #[test]
    fn format_quoted_markdown_preserves_python_indentation_and_mixed_languages() {
        let src = "摘要 — mixed 中文 & English\r\n\r\n```python\nfor item in items:\n    if item.ready:\n        emit(item)\n```\n";
        let quoted = format_quoted_markdown(src);
        assert_eq!(
            quoted,
            "> 摘要 — mixed 中文 & English\n>\n> ```python\n> for item in items:\n>     if item.ready:\n>         emit(item)\n> ```\n\n"
        );
        assert_eq!(format_quoted_markdown("   \n\t  "), "");
    }

    #[test]
    fn format_turn_preview_markdown_closes_unfinished_fences() {
        let turn = unit("```python\ndef f():\n    return 1", 10);
        let md =
            format_turn_preview_markdown(OutputKind::Assistant, &turn, TimestampGranularity::Off);
        assert!(md.starts_with("**Assistant**\n```python\n"));
        assert!(md.ends_with("\n```"));
    }

    #[test]
    fn context_previews_show_both_speakers_on_backscroll_and_outside_visible_window() {
        let tokens = PortalVisualTokens::default();
        let renderer = Renderer {
            tokens: &tokens,
            viewport: DEFAULT_PORTAL_SIZE,
        };
        let geometry = renderer.geometry();
        let mut state = view();
        state.latest_viewer_turn = Some(TranscriptUnit {
            sequence: 1,
            output_kind: OutputKind::Viewer,
            ..unit("Owner question 中文", 10)
        });
        state.latest_assistant_turn = Some(unit("Assistant answer with code", 20));
        // Even when both retained turns fell outside the visible_transcript window,
        // context_previews surfaces both without requiring any agent re-fetch.
        let both = context_previews(
            &state,
            geometry,
            tokens.transcript_font_size_px,
            tokens.line_height_multiplier,
        );
        assert_eq!(both.len(), 2);
        assert_eq!(
            both[0],
            (OutputKind::Viewer, "You · Owner question 中文".into())
        );
        assert_eq!(
            both[1],
            (
                OutputKind::Assistant,
                "Assistant · Assistant answer with code".into()
            )
        );

        // When both are in visible_transcript and fit in view, scrolled_up alone triggers both strips.
        state
            .input_history
            .push(state.latest_viewer_turn.clone().unwrap());
        state
            .visible_transcript
            .push(state.latest_assistant_turn.clone().unwrap());
        assert!(
            context_previews(
                &state,
                geometry,
                tokens.transcript_font_size_px,
                tokens.line_height_multiplier,
            )
            .is_empty()
        );
        state.scrolled_up = true;
        let on_scroll = context_previews(
            &state,
            geometry,
            tokens.transcript_font_size_px,
            tokens.line_height_multiplier,
        );
        assert_eq!(on_scroll.len(), 2);
        let rendered = render(&state, &tokens, DEFAULT_PORTAL_SIZE, 40);
        assert_eq!(rendered.context_previews.len(), 2);
        let transcript_part = rendered
            .surface
            .parts
            .iter()
            .find(|p| p.kind == PortalPartKind::Transcript)
            .expect("transcript part");
        for entry in &rendered.context_previews {
            assert!(entry.rect.width > 0.0 && entry.quote_rect.width > 0.0);
            assert!(entry.rect.x + entry.rect.width <= entry.quote_rect.x + 0.01);
            assert!(
                entry.rect.y + entry.rect.height <= transcript_part.bounds.y + 0.01,
                "context strip must sit strictly above Transcript surface part"
            );
        }

        // Multiple smaller assistant turns pushing viewer turn outside 16 KiB render window
        // must still trigger the viewer context strip even when scrolled_up is false.
        let mut multi = view();
        let v = TranscriptUnit {
            sequence: 1,
            output_kind: OutputKind::Viewer,
            ..unit("Early owner prompt", 10)
        };
        multi.input_history.push(v.clone());
        multi.latest_viewer_turn = Some(v);
        multi.visible_transcript.push(TranscriptUnit {
            sequence: 2,
            ..unit(&"a".repeat(10_000), 20)
        });
        multi.visible_transcript.push(TranscriptUnit {
            sequence: 3,
            ..unit(&"b".repeat(10_000), 30)
        });
        let latest_a = TranscriptUnit {
            sequence: 4,
            ..unit("Done.", 40)
        };
        multi.visible_transcript.push(latest_a.clone());
        multi.latest_assistant_turn = Some(latest_a);
        let multi_strips = context_previews(
            &multi,
            geometry,
            tokens.transcript_font_size_px,
            tokens.line_height_multiplier,
        );
        assert_eq!(
            multi_strips,
            vec![(OutputKind::Viewer, "You · Early owner prompt".into())]
        );
    }
}
