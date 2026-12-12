//! Pure portal presentation: scene nodes, overlay affordances and a PortalSurface.
//! The runtime owns placement, leases and drafts; rendering never builds wire messages.
use crate::tokens::PortalVisualTokens;
use crate::{
    ComposerStatus, InputDeliveryState, OutputKind, PortalError, PortalInputFeedback,
    PortalInputFeedbackState, PortalView, ProjectedPortalPresentation, ProjectionLifecycleState,
    TranscriptUnit,
};
use tze_hud_config::TimestampGranularity;
use tze_hud_scene::types::{
    HitRegionNode, LifecycleAccent, Node, NodeData, PortalDisplayState, PortalIdentity,
    PortalLifecycleState, PortalPart, PortalPartKind, PortalPeerClass, PortalSurface,
    SolidColorNode, TextColorRun, TextMarkdownNode, TextOverflow,
};
use tze_hud_scene::{Rect, Rgba, SceneId};

const PORTAL_DISCONNECT_MARKER_LINE: &str = "⊘ disconnected — stream stale";
const PORTAL_EMPTY_READY_LINE: &str = "Ready — waiting for the first message.";
const PORTAL_CONNECTING_LINE: &str = "◌ Connecting… — waiting for the session to come online.";
const PORTAL_UNREAD_DIVIDER_LINE: &str = "─── unread ───";
const PORTAL_ACTIVITY_MARKER_LINE: &str = "⋯ writing";
const PORTAL_STREAMING_CURSOR_GLYPH: &str = " ▍";
const PORTAL_TIMESTAMP_SEPARATOR: &str = " · ";
const WALL_CLOCK_MINUTE_US: u64 = 60_000_000;
pub const PORTAL_ACTIVITY_QUIESCE_WINDOW_US: u64 = 2_000_000;
const MAX_PORTAL_MARKDOWN_BYTES: usize = 16_384;
const EXPANDED_PORTAL_CORNER_RADIUS_PX: f32 = 14.0;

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

pub struct PortalRender {
    pub root: Node,
    pub children: Vec<Node>,
    pub accent: Option<LifecycleAccent>,
    pub unread: usize,
    pub surface: PortalSurface,
    pub composer: Option<HitRegionNode>,
}

pub fn render(
    view: &PortalView,
    tokens: &PortalVisualTokens,
    viewport: Size,
    now_us: u64,
) -> PortalRender {
    let renderer = Renderer { tokens, viewport };
    let (root, children) = renderer.portal_node(view, SceneId::new(), now_us);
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
            ProjectedPortalPresentation::Expanded => renderer.geometry().input_pane,
            ProjectedPortalPresentation::Collapsed => renderer.bounds(),
        },
        interaction_id: format!("{}-composer", view.portal_id),
        accepts_focus: true,
        accepts_pointer: true,
        accepts_composer_input: true,
        ..Default::default()
    });
    PortalRender {
        root,
        children,
        accent,
        unread: view.unread_output_count.unwrap_or(0),
        surface: renderer.surface(view),
        composer,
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
                Some(ProjectionLifecycleState::Active | ProjectionLifecycleState::Attached) => {
                    PortalLifecycleState::Active
                }
                Some(
                    ProjectionLifecycleState::Degraded | ProjectionLifecycleState::HudUnavailable,
                ) => PortalLifecycleState::Degraded,
                _ => PortalLifecycleState::Detached,
            },
            display_state: match state.presentation {
                ProjectedPortalPresentation::Expanded => PortalDisplayState::Expanded,
                ProjectedPortalPresentation::Collapsed => PortalDisplayState::Collapsed,
            },
            parts,
        }
    }
    fn solid_node(id: SceneId, color: Rgba, bounds: Rect, radius: f32) -> Node {
        Node {
            id,
            children: vec![],
            layout: Default::default(),
            data: NodeData::SolidColor(SolidColorNode {
                color,
                bounds,
                radius: Some(radius),
            }),
        }
    }
    fn chrome_text_node(content: String, bounds: Rect, color: Rgba, font_size_px: f32) -> Node {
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
    fn geometry(&self) -> ExpandedPortalGeometry {
        let full = self.bounds();
        let header_h = self.tokens.header_height_px.max(0.0).min(full.height);
        let body = (full.height - header_h).max(0.0);
        let inset = self
            .tokens
            .content_inset_px
            .clamp(1.0, (full.width / 4.0).max(1.0));
        let line = self.tokens.composer_font_size_px * 1.5;
        // Keep at least half the body available for reading. The draft wraps
        // into the space above the hint, then the compositor scrolls it locally.
        let input_h = (line * 4.0 + inset * 2.0).min(body / 2.0);
        let input_pane = Rect::new(0.0, full.height - input_h, full.width, input_h);
        let gap = self.tokens.section_gap_px.clamp(0.0, body * 0.1);
        let divider = Rect::new(0.0, input_pane.y - gap, full.width, gap);
        let output_pane = Rect::new(0.0, header_h, full.width, (divider.y - header_h).max(0.0));
        let width = (full.width - inset * 2.0).max(0.0);
        let hint_h = line.min((input_h - line - 2.0 * inset).max(0.0));
        let input_content = Rect::new(inset, full.height - hint_h, width, hint_h);
        let output_content = Rect::new(
            inset,
            header_h + inset,
            width,
            (output_pane.height - 2.0 * inset).max(0.0),
        );
        ExpandedPortalGeometry {
            full,
            header: Rect::new(0.0, 0.0, full.width, header_h),
            input_pane,
            input_content,
            output_pane,
            output_content,
            divider,
            preview: Rect::new(inset, header_h, width, line),
        }
    }
    fn portal_node(
        &self,
        state: &PortalView,
        root_id: SceneId,
        now_wall_us: u64,
    ) -> (Node, Vec<Node>) {
        if state.presentation == ProjectedPortalPresentation::Collapsed {
            return (
                self.portal_text_node(state, root_id, now_wall_us),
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
        let header_background = if state.connection_degraded {
            self.tokens.transcript_dim_background
        } else {
            frame_color
        };
        let output_background = if state.connection_degraded {
            self.tokens.transcript_dim_background
        } else {
            self.tokens.transcript_background
        };
        // The preview sits on the part boundary, outside the scrolled
        // document. It never receives link, selection or wheel hit regions.
        let preview = context_preview(state, geometry, self.tokens.transcript_font_size_px);
        if let (Some(_), NodeData::TextMarkdown(text)) = (&preview, &mut transcript.data) {
            text.bounds.y += geometry.preview.height;
            text.bounds.height -= geometry.preview.height;
        }
        let title = state.display_name.as_deref().unwrap_or("Projected session");
        let mut header_title = match state.lifecycle_state {
            Some(lifecycle) => format!("{title} · {lifecycle:?}"),
            None => title.to_string(),
        };
        if let Some(unread) = unread_indicator_line(state.unread_output_count) {
            header_title.push_str(" · ");
            header_title.push_str(&unread);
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

        let mut root = Self::solid_node(
            root_id,
            frame_color,
            geometry.full,
            EXPANDED_PORTAL_CORNER_RADIUS_PX,
        );
        let mut children = vec![
            Self::solid_node(
                SceneId::new(),
                header_background,
                geometry.header,
                EXPANDED_PORTAL_CORNER_RADIUS_PX,
            ),
            Self::chrome_text_node(
                header_title,
                geometry.header,
                self.tokens.header_text_color,
                self.tokens.header_font_size_px,
            ),
            Self::solid_node(
                SceneId::new(),
                self.tokens.composer_background,
                geometry.input_pane,
                EXPANDED_PORTAL_CORNER_RADIUS_PX,
            ),
            Self::chrome_text_node(
                composer_line(state),
                geometry.input_content,
                self.tokens.composer_text_color,
                self.tokens.composer_font_size_px,
            ),
            Self::solid_node(
                SceneId::new(),
                output_background,
                geometry.output_pane,
                EXPANDED_PORTAL_CORNER_RADIUS_PX,
            ),
            transcript,
            Self::solid_node(
                SceneId::new(),
                self.tokens.divider_color,
                geometry.divider,
                0.0,
            ),
        ];
        if let Some(line) = preview {
            children.push(Self::chrome_text_node(
                line,
                geometry.preview,
                self.tokens.header_text_color,
                self.tokens.composer_font_size_px,
            ));
        }
        root.children = children.iter().map(|node| node.id).collect();
        (root, children)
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
fn format_wall_clock_arrival_hhmm(appended_at_wall_us: u64) -> String {
    let seconds_of_day = (appended_at_wall_us / 1_000_000) % 86_400;
    let hours = seconds_of_day / 3_600;
    let minutes = (seconds_of_day % 3_600) / 60;
    format!("{hours:02}:{minutes:02}")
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
        return empty_portal_markdown(state).into();
    }
    let mut content = visible_transcript_markdown(state, timestamps);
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
        content.drain(..cut);
    }
    content
}
fn collapsed_markdown(state: &PortalView) -> String {
    let title = state.display_name.as_deref().unwrap_or("Projected session");
    let mut result = format!("**{title}**\n`{}` · Collapsed · Ambient", state.portal_id);
    if let Some(line) = unread_indicator_line(state.unread_output_count) {
        push_line(&mut result, &line);
    }
    if awaiting_reply(state) {
        push_line(&mut result, "? awaiting reply");
    }
    if state.latest_viewer_delivery_state == Some(InputDeliveryState::Delivered) {
        push_line(&mut result, "✓✓ delivered");
    }
    if state.connection_degraded {
        push_line(&mut result, PORTAL_DISCONNECT_MARKER_LINE);
    }
    if let Some(lifecycle) = state.lifecycle_state {
        push_line(
            &mut result,
            &format!("status: {} {lifecycle:?}", lifecycle_glyph(lifecycle)),
        );
    }
    if let Some(note) = &state.status_text {
        push_line(&mut result, &format!("note: {note}"));
    }
    let preview = state
        .visible_transcript
        .last()
        .map(|u| u.output_text.as_str())
        .unwrap_or("compact projection affordance");
    push_line(&mut result, &clamp_one_line(preview, 160));
    let tail_start = result.len();
    push_input_status_lines(&mut result, state);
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
    if let Some(feedback) = &state.last_input_feedback {
        if feedback.feedback_state == PortalInputFeedbackState::Rejected {
            return composer_feedback_line(feedback);
        }
    }
    if state.composer == ComposerStatus::AtCapacity {
        return "Message limit reached".into();
    }
    if state.latest_viewer_delivery_state == Some(InputDeliveryState::Delivered) {
        return "Delivered".into();
    }
    if let Some(pending) = state.pending_input_count.filter(|n| *n > 0) {
        return format!("Queued · {pending}");
    }
    "Alt+I to reply · Enter to send · Shift+Enter for a new line".into()
}

fn push_input_status_lines(result: &mut String, state: &PortalView) {
    if let Some(pending) = state.pending_input_count {
        push_line(result, &format!("pending HUD input: {pending}"));
    }
    if let Some(feedback) = &state.last_input_feedback {
        push_line(result, &composer_feedback_line(feedback));
    }
}

fn composer_feedback_line(feedback: &PortalInputFeedback) -> String {
    match feedback.feedback_state {
        PortalInputFeedbackState::Accepted => "✓ sent".to_string(),
        PortalInputFeedbackState::Rejected => {
            let reason = match feedback.error_code {
                Some(PortalError::NotHeld) => "the agent is disconnected".to_string(),
                Some(PortalError::QueueFull) => {
                    "too many replies waiting — try again shortly".to_string()
                }
                Some(PortalError::TooLarge { .. }) => "message too long".to_string(),
                _ => clamp_one_line(&feedback.status_summary, 160),
            };
            format!("⚠ not sent — {reason}")
        }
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
    let mut marker = |color, offset| {
        runs.push(TextColorRun {
            start_byte: offset,
            end_byte: offset,
            color,
        })
    };
    if state.connection_degraded {
        marker(tokens.stale_marker_color, 0);
    }
    if let Some(lifecycle) = state.lifecycle_state {
        marker(lifecycle_accent_color(lifecycle, tokens), 0);
    }
    if state.unread_output_count.unwrap_or(0) > 0 {
        marker(tokens.unread_indicator_color, 0);
    }
    if expanded && unread_divider_boundary(state).is_some() {
        marker(tokens.unread_divider_color, 0);
    }
    if awaiting_reply(state) {
        marker(tokens.awaiting_reply_color, 0);
    }
    if expanded && empty {
        marker(
            if state.has_ever_connected {
                tokens.empty_state_color
            } else {
                tokens.connecting_marker_color
            },
            0,
        );
    }
    if agent_activity_active(state, now_us) {
        marker(tokens.activity_cue_color, 0);
        if let Ok(end) = u32::try_from(content_len) {
            marker(tokens.streaming_cursor_color, end);
        }
    }
    if state.latest_viewer_delivery_state == Some(InputDeliveryState::Delivered) {
        marker(tokens.delivery_delivered_color, 0);
    }
    if expanded && !empty && tokens.timestamp_granularity != TimestampGranularity::Off {
        marker(tokens.timestamp_color, 0);
    }
    runs.into_boxed_slice()
}

fn unread_indicator_line(unread_output_count: Option<usize>) -> Option<String> {
    match unread_output_count {
        Some(count) if count > 0 => Some(format!("{count} unread")),
        _ => None,
    }
}

fn unread_divider_boundary(state: &PortalView) -> Option<usize> {
    let count = match state.visible_unread_output_count {
        Some(count) if count > 0 => count,
        _ => return None,
    };
    let mut agent_seen = 0usize;
    let mut boundary = None;
    for (index, unit) in state.visible_transcript.iter().enumerate().rev() {
        if unit.output_kind != OutputKind::Viewer {
            agent_seen += 1;
            boundary = Some(index);
            if agent_seen == count {
                break;
            }
        }
    }
    boundary
}

fn latest_turn(state: &PortalView) -> Option<&TranscriptUnit> {
    state
        .visible_transcript
        .last()
        .into_iter()
        .chain(state.input_history.last())
        .max_by_key(|u| u.sequence)
}
fn awaiting_reply(state: &PortalView) -> bool {
    latest_turn(state).is_some_and(|unit| unit.expects_reply)
}

fn lifecycle_glyph(lifecycle: ProjectionLifecycleState) -> char {
    match lifecycle {
        ProjectionLifecycleState::Active => '◆',
        ProjectionLifecycleState::Attached => '◇',
        ProjectionLifecycleState::Degraded | ProjectionLifecycleState::HudUnavailable => '◈',
        ProjectionLifecycleState::Detached
        | ProjectionLifecycleState::CleanupPending
        | ProjectionLifecycleState::Expired => '○',
    }
}

fn lifecycle_accent_color(
    lifecycle: ProjectionLifecycleState,
    tokens: &PortalVisualTokens,
) -> Rgba {
    match lifecycle {
        ProjectionLifecycleState::Active => tokens.lifecycle_active_color,
        ProjectionLifecycleState::Attached => tokens.lifecycle_attached_color,
        ProjectionLifecycleState::Degraded | ProjectionLifecycleState::HudUnavailable => {
            tokens.lifecycle_attention_color
        }
        ProjectionLifecycleState::Detached
        | ProjectionLifecycleState::CleanupPending
        | ProjectionLifecycleState::Expired => tokens.lifecycle_inactive_color,
    }
}

fn empty_portal_markdown(state: &PortalView) -> &'static str {
    if !state.has_ever_connected {
        return PORTAL_CONNECTING_LINE;
    }
    PORTAL_EMPTY_READY_LINE
}

/// Keep a short, fixed reminder of the previous speaker when the latest
/// exchange alone would fill the viewport. Shaped rows are unavailable in
/// this pure renderer, so estimate wrapping conservatively from the type size.
fn context_preview(
    state: &PortalView,
    geometry: ExpandedPortalGeometry,
    font: f32,
) -> Option<String> {
    let assistant = state.visible_transcript.last()?;
    let viewer = state.input_history.last()?;
    let (speaker, previous) = if viewer.sequence < assistant.sequence {
        ("You", viewer)
    } else {
        ("Assistant", assistant)
    };
    let bounds = geometry.output_content;
    if bounds.height < geometry.preview.height * 3.0 {
        return None;
    }
    let columns = (bounds.width / (font * 0.6)).max(1.0) as usize;
    let rows = [viewer, assistant]
        .iter()
        .flat_map(|turn| turn.output_text.lines())
        .map(|line| line.chars().count().max(1).div_ceil(columns))
        .sum::<usize>();
    if (rows + 3) as f32 * font * 1.5 <= bounds.height {
        return None;
    }
    let first = previous
        .output_text
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(format!("{speaker} · {}", clamp_utf8(first, columns)))
}

// A partial stream must not style subsequent turns as code. Match the
// compositor's line-based backtick and tilde fences in the render copy only.
fn unfinished_fence(text: &str) -> Option<&str> {
    let mut open: Option<&str> = None;
    for line in text.lines().map(str::trim) {
        let Some(marker @ (b'`' | b'~')) = line.bytes().next() else {
            continue;
        };
        let len = line.bytes().take_while(|&b| b == marker).count();
        if let Some(fence) = open {
            if len == line.len() && line.starts_with(fence) {
                open = None;
            }
        } else if len >= 3 {
            open = Some(&line[..len]);
        }
    }
    open
}

fn visible_transcript_markdown(state: &PortalView, timestamps: TimestampGranularity) -> String {
    // Both histories share the hub's sequence. In-place revisions change
    // the time, never the sequence or position relative to local replies.
    let unread = unread_divider_boundary(state);
    let mut units: Vec<_> = state
        .visible_transcript
        .iter()
        .enumerate()
        .map(|(index, unit)| (unit, unread == Some(index)))
        .chain(state.input_history.iter().map(|unit| (unit, false)))
        .collect();
    units.sort_by_key(|(unit, _)| unit.sequence);
    let mut result = String::new();
    let mut last_stamped_minute = None;
    for (index, &(unit, is_unread_boundary)) in units.iter().enumerate() {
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
        if !state.input_history.is_empty() {
            result.push_str(match unit.output_kind {
                OutputKind::Viewer => "**You**",
                OutputKind::Assistant => "**Assistant**",
            });
            if show_stamp {
                result.push_str(PORTAL_TIMESTAMP_SEPARATOR);
            }
        }
        if show_stamp {
            result.push_str(&format_wall_clock_arrival_hhmm(unit.appended_at_wall_us));
            last_stamped_minute = Some(minute_bucket);
        }
        if !state.input_history.is_empty() || show_stamp {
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

fn clamp_one_line(text: &str, max_bytes: usize) -> String {
    clamp_utf8(text.lines().next().unwrap_or_default(), max_bytes).to_string()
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

fn push_line(result: &mut String, line: &str) {
    if !result.is_empty() {
        result.push('\n');
    }
    result.push_str(line);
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
            assert!(collapsed_markdown(&state).contains(&format!("status: {glyph} {lifecycle:?}")));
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
            "00:00\na\n---\nb\n---\n00:01\nc"
        );
        assert_eq!(
            visible_transcript_markdown(&state, TimestampGranularity::PerTurn),
            "00:00\na\n---\n00:00\nb\n---\n00:01\nc"
        );
        assert_eq!(
            visible_transcript_markdown(&state, TimestampGranularity::Off),
            "a\n---\nb\n---\nc"
        );
        assert_eq!(
            format_wall_clock_arrival_hhmm((13 * 3600 + 45 * 60 + 59) * 1_000_000 + 999_999),
            "13:45"
        );
        state.visible_transcript = vec![unit("it is really 23:59", 0)];
        assert_eq!(
            visible_transcript_markdown(&state, TimestampGranularity::PerTurn),
            "00:00\nit is really 23:59"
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
        assert_eq!(
            context_preview(&state, geometry, tokens.transcript_font_size_px),
            None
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
                NodeData::TextMarkdown(text) if text.content == expected && text.bounds.y == geometry.output_pane.y)));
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
}
