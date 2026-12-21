//! One local viewport over independent, session-owned portal leases.
//! A tab label is presentation only. Every action carries the live tile id.
use super::*;
use tze_hud_portal::render::{
    chrome_text_node as text, format_quoted_markdown, format_turn_preview_markdown, solid_node,
};
use tze_hud_scene::{HitRegionNode, Node, NodeData, PortalPartKind, TextAlign, TextOverflow};

const DRAWER_ID_PREFIX: &str = "drawer:";
const PICKER_MAX_QUERY_BYTES: usize = 128;

/// Saved reading position returned when an expanded local preview closes so
/// callers can restore both scene scroll offsets and `InputProcessor::scroll_state`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct PreviewRestore {
    pub(crate) tile_id: SceneId,
    pub(crate) speaker: OutputKind,
    pub(crate) scroll: (f32, f32),
    pub(crate) follow_tail: Option<bool>,
    pub(crate) was_composer_focused: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrawerAction {
    Select(SceneId),
    Next,
    Previous,
    First,
    Last,
    Minimize,
    Close,
    Settings,
    Smaller,
    Larger,
    Compact,
    Fill,
    Reset,
    TogglePicker,
    ClosePicker,
    PickerMove(i32),
    PickerJump(bool),
    PickerAccept,
    PickerBackspace,
    PickerSpace,
    OpenPreview(OutputKind),
    ClosePreview,
    Quote(Option<OutputKind>),
}

#[derive(Clone, Debug)]
struct PickerState {
    query: String,
    selected: usize,
    was_minimized: bool,
}

#[derive(Clone, Copy, Debug)]
struct PreviewState {
    tile_id: SceneId,
    speaker: OutputKind,
    saved_scroll: (f32, f32),
    saved_follow_tail: Option<bool>,
    was_composer_focused: bool,
}

#[derive(Default)]
pub(super) struct Drawer {
    tabs: Vec<Conversation>,
    active: Option<SceneId>,
    scroll_first: usize,
    closed: bool,
    minimized: bool,
    expanded: Option<Rect>,
    restore: Option<Rect>,
    controls: Vec<(Rect, DrawerAction, Option<String>)>,
    press: Option<(SceneId, DrawerAction)>,
    dirty: bool,
    settings: bool,
    compact: bool,
    zoom: i8,
    picker: Option<PickerState>,
    preview: Option<PreviewState>,
    pending_preview_restore: Option<PreviewRestore>,
    pub(super) last_scrolled_up: Option<(SceneId, bool)>,
}

struct Conversation {
    key: PortalKey,
    id: SceneId,
    project: String,
    topic: String,
    outputs: u64,
    unread: bool,
}

fn drawer_hit_node(bounds: Rect, id: &str, enabled: bool) -> Node {
    Node {
        id: SceneId::new(),
        children: vec![],
        layout: Default::default(),
        data: NodeData::HitRegion(HitRegionNode {
            bounds,
            interaction_id: format!("{DRAWER_ID_PREFIX}{id}"),
            accepts_focus: enabled,
            accepts_pointer: enabled,
            accepts_composer_input: false,
            ..Default::default()
        }),
    }
}

fn drawer_text(
    content: String,
    bounds: Rect,
    color: tze_hud_scene::Rgba,
    font_size_px: f32,
    align: TextAlign,
) -> Node {
    let mut node = text(content, bounds, color, font_size_px);
    if let NodeData::TextMarkdown(tm) = &mut node.data {
        tm.alignment = align;
        tm.overflow = TextOverflow::Ellipsis;
    }
    node
}

impl Drawer {
    /// A drag can change position without dirtying any content. Mirror those
    /// bounds too, or take the previous process's placement on first paint.
    pub(super) fn handoff(&self, hub: &mut PortalHub, painting: bool) -> Option<DrawerPlacement> {
        if self.active.is_none() && painting {
            return hub.drawer.take();
        }
        if let (Some(view), Some(bounds)) = (&mut hub.drawer, self.expanded) {
            view.bounds = bounds;
        }
        None
    }

    pub(super) fn bounds(&self, scene: &SceneGraph) -> Option<Rect> {
        self.expanded.filter(|b| b.is_within(&scene.display_area))
    }

    pub(super) fn remember(&mut self, scene: &SceneGraph) {
        if let Some(tile) = self.active.and_then(|id| scene.tiles.get(&id)) {
            let mut rect = tile.bounds;
            if let Some(old) = self.expanded {
                if self.minimized {
                    rect.height = old.height;
                }
                let resized = old.width != rect.width || old.height != rect.height;
                self.dirty |= resized;
                if resized {
                    self.restore = None;
                }
            }
            self.expanded = Some(rect);
        }
    }

    pub(super) fn style(&self, t: &mut PortalVisualTokens) {
        let em = t.header_font_size_px;
        t.header_height_px = em * if self.settings { 6.8 } else { 4.3 };
        let factor = 1. + f32::from(self.zoom) * 0.1;
        t.transcript_font_size_px *= factor;
        t.composer_font_size_px *= factor;
        if self.compact {
            t.line_height_multiplier = (t.line_height_multiplier * 0.85).max(1.15);
            t.content_inset_px = (t.content_inset_px * 0.75).max(8.0 * t.px_scale);
            t.section_gap_px *= 0.5;
        }
    }

    pub(super) fn compact_line_height(&self, t: &PortalVisualTokens) -> Option<f32> {
        self.compact
            .then(|| (t.line_height_multiplier * 0.85).max(1.15))
    }

    fn disambiguated_topic(&self, tab_index: usize) -> String {
        let tab = &self.tabs[tab_index];
        let dup_total = self
            .tabs
            .iter()
            .filter(|o| o.project == tab.project && o.topic == tab.topic)
            .count();
        if dup_total <= 1 {
            return tab.topic.clone();
        }
        let ord = self.tabs[..=tab_index]
            .iter()
            .filter(|o| o.project == tab.project && o.topic == tab.topic)
            .count();
        format!("{} #{ord}", tab.topic)
    }

    fn picker_matches(&self, query: &str) -> Vec<(usize, SceneId, String, String, String, bool)> {
        let needle = query.trim().to_lowercase();
        self.tabs
            .iter()
            .enumerate()
            .filter_map(|(i, tab)| {
                let topic = self.disambiguated_topic(i);
                let agent = tze_hud_scene::scope::owner_agent(&tab.key.agent).to_string();
                let matches = needle.is_empty()
                    || tab.project.to_lowercase().contains(&needle)
                    || topic.to_lowercase().contains(&needle)
                    || agent.to_lowercase().contains(&needle);
                matches.then(|| (i, tab.id, tab.project.clone(), topic, agent, tab.unread))
            })
            .collect()
    }

    // Layout returns the same rectangles used by pointer dispatch. The top band
    // alone belongs to the drag recognizer, including over the active tab.
    pub(super) fn decorate(
        &mut self,
        key: &PortalKey,
        state: &PortalView,
        t: &PortalVisualTokens,
        size: Size,
        r: &mut PortalRender,
    ) {
        let Some(index) = self.tabs.iter().position(|tab| tab.key == *key) else {
            return;
        };
        if Some(self.tabs[index].id) != self.active {
            return;
        }
        let scale = t.px_scale.max(0.5);
        let em = t
            .header_font_size_px
            .min(size.width / 16.)
            .min(size.height / 4.3)
            .max(1.);
        let strip = em * 1.25;
        let height = 3. * em;
        let width = size.width;
        let hairline = scale.round().max(1.0);
        self.controls.clear();
        let mut nodes = Vec::new();
        let line = |bounds, color| solid_node(SceneId::new(), color, bounds, None);
        let on_surface = t.header_text_color;
        let muted = t.muted_text_color;
        let primary = t.primary_color;
        let show_next = self.tabs.len() > 1;
        let btn_count = if show_next { 4 } else { 3 };
        let min_btn = 24.0 * scale;
        let control = (em * 2.1)
            .max(min_btn)
            .min((width * 0.55) / btn_count as f32)
            .max(min_btn);
        let base_free = (width - (control * btn_count as f32).min(width)).max(0.0);
        let mut count = ((base_free / (em * 9.5)).floor() as usize).clamp(1, self.tabs.len());
        let next_w = if show_next && self.tabs.len() > count {
            let cap = (width - control * 3.0 - em * 6.0).max(control);
            (em * 3.2).max(control).min(cap)
        } else {
            control
        };
        let controls_w = (control * 3.0 + if show_next { next_w } else { 0.0 }).min(width);
        let free = (width - controls_w).max(0.0);
        count = ((free / (em * 9.5)).floor() as usize).clamp(1, self.tabs.len());
        let max_first = self.tabs.len().saturating_sub(count);
        if index < self.scroll_first {
            self.scroll_first = index;
        } else if index >= self.scroll_first + count {
            self.scroll_first = index + 1 - count;
        }
        let first = self.scroll_first.min(max_first);
        self.scroll_first = first;
        let hidden = self.tabs.len().saturating_sub(count);
        let off_page_unread = self
            .tabs
            .iter()
            .enumerate()
            .any(|(i, tab)| (i < first || i >= first + count) && tab.unread);
        let tab_width = free / count as f32;
        for (i, tab) in self.tabs.iter().skip(first).take(count).enumerate() {
            let abs_idx = first + i;
            let x = i as f32 * tab_width;
            let selected = Some(tab.id) == self.active;
            let rect = Rect::new(x, strip, tab_width, height);
            let agent = tze_hud_scene::scope::owner_agent(&tab.key.agent);
            let topic = self.disambiguated_topic(abs_idx);
            let tip = format!("{} · {} · {agent}", tab.project, topic);
            self.controls
                .push((rect, DrawerAction::Select(tab.id), Some(tip)));
            nodes.push(drawer_hit_node(rect, &format!("tab:{}", tab.id), true));
            let dot_pad = if tab.unread {
                let d = (em * 0.42).max(5.0 * scale);
                nodes.push(solid_node(
                    SceneId::new(),
                    primary,
                    Rect::new(x + em * 0.35, strip + em * 0.45, d, d),
                    Some(d * 0.5),
                ));
                em * 0.75
            } else {
                0.0
            };
            let title_text = if selected {
                format!("**{}**", tab.project)
            } else {
                tab.project.clone()
            };
            nodes.push(drawer_text(
                title_text,
                Rect::new(
                    x + em * 0.35 + dot_pad,
                    strip,
                    (tab_width - em * 0.65 - dot_pad).max(1.0),
                    em * 1.45,
                ),
                if selected { on_surface } else { muted },
                em,
                TextAlign::Start,
            ));
            let sub = if tab.project == topic {
                agent.to_string()
            } else {
                format!("{topic} · {agent}")
            };
            nodes.push(drawer_text(
                sub,
                Rect::new(
                    x + em * 0.35,
                    strip + em * 1.45,
                    (tab_width - em * 0.65).max(1.0),
                    em * 1.25,
                ),
                muted,
                em * 0.82,
                TextAlign::Start,
            ));
            if selected {
                let bar_h = (em * 0.18).max(2.0 * scale);
                nodes.push(line(
                    Rect::new(x, strip + height - bar_h, tab_width, bar_h),
                    primary,
                ));
            }
        }
        use DrawerAction::*;
        let mut add_btn = |nodes: &mut Vec<Node>,
                           rect: Rect,
                           action: DrawerAction,
                           id: &str,
                           label: String,
                           enabled: bool,
                           active: bool,
                           dot: bool| {
            if enabled {
                self.controls.push((rect, action, None));
            }
            if active {
                nodes.push(solid_node(
                    SceneId::new(),
                    t.primary_container_color,
                    Rect::new(
                        rect.x + 2.0 * scale,
                        rect.y + 3.0 * scale,
                        (rect.width - 4.0 * scale).max(1.0),
                        (rect.height - 6.0 * scale).max(1.0),
                    ),
                    Some(4.0 * scale),
                ));
            }
            nodes.push(drawer_hit_node(rect, id, enabled));
            let mut fg = if active {
                t.on_primary_container_color
            } else if enabled {
                on_surface
            } else {
                muted
            };
            if !enabled {
                fg.a *= 0.45;
            }
            let lh = em * 1.4;
            nodes.push(drawer_text(
                label,
                Rect::new(
                    rect.x,
                    rect.y + ((rect.height - lh) * 0.5).max(0.0),
                    rect.width,
                    lh,
                ),
                fg,
                em * 0.92,
                TextAlign::Center,
            ));
            if dot {
                let d = (em * 0.38).max(5.0 * scale);
                nodes.push(solid_node(
                    SceneId::new(),
                    primary,
                    Rect::new(
                        rect.x + rect.width - d - 3.0 * scale,
                        rect.y + 4.0 * scale,
                        d,
                        d,
                    ),
                    Some(d * 0.5),
                ));
            }
        };
        let mut bx = free;
        if show_next {
            let lbl = if hidden > 0 {
                format!("+{hidden} ›")
            } else {
                "›".into()
            };
            let r = Rect::new(bx, strip, next_w, height);
            add_btn(
                &mut nodes,
                r,
                TogglePicker,
                "next",
                lbl,
                true,
                self.picker.is_some(),
                off_page_unread,
            );
            bx += next_w;
        }
        let min_lbl = if self.minimized { "+" } else { "−" };
        for (action, id, label, active) in [
            (Settings, "settings", "Aa", self.settings),
            (Minimize, "minimize", min_lbl, false),
            (Close, "close", "×", false),
        ] {
            let r = Rect::new(bx, strip, control, height);
            add_btn(&mut nodes, r, action, id, label.into(), true, active, false);
            bx += control;
        }
        if self.settings {
            let (bar_y, bar_h, w) = (strip + height, em * 2.5, width / 7.);
            nodes.push(line(
                Rect::new(0., bar_y, width, bar_h),
                t.surface_container_high,
            ));
            nodes.push(line(
                Rect::new(0., bar_y, width, hairline),
                t.outline_variant_color,
            ));
            let size_dp = (t.transcript_font_size_px / scale).round() as i32;
            let lh = em * 1.3;
            nodes.push(drawer_text(
                format!("{size_dp}dp"),
                Rect::new(w, bar_y + ((bar_h - lh) * 0.5).max(0.0), w, lh),
                muted,
                em * 0.85,
                TextAlign::Center,
            ));
            let can_quote = state.interaction_enabled
                && (state.latest_assistant_turn.is_some() || state.latest_viewer_turn.is_some());
            for (col, action, id, label, enabled, active) in [
                (0., Smaller, "smaller", "A−", self.zoom > -2, false),
                (2., Larger, "larger", "A+", self.zoom < 4, false),
                (
                    3.,
                    Compact,
                    "compact",
                    if self.compact { "Normal" } else { "Compact" },
                    true,
                    self.compact,
                ),
                (
                    4.,
                    Fill,
                    "fill",
                    if self.restore.is_some() {
                        "Restore"
                    } else {
                        "Fill"
                    },
                    true,
                    self.restore.is_some(),
                ),
                (5., Quote(None), "quote", "Quote", can_quote, false),
                (6., Reset, "reset", "Reset", true, false),
            ] {
                add_btn(
                    &mut nodes,
                    Rect::new(w * col, bar_y, w, bar_h),
                    action,
                    id,
                    label.into(),
                    enabled,
                    active,
                    false,
                );
            }
        }
        // Ellipsize header title well clear of the centered drag pill.
        let drag_half = (16.0 * scale).max(em * 1.2);
        let title_w = (width * 0.5 - drag_half - em * 0.8).max(0.0);
        if let Some(NodeData::TextMarkdown(title)) = r.children.get_mut(1).map(|n| &mut n.data) {
            title.bounds = Rect::new(em * 0.4, 0., title_w, strip);
            title.font_size_px = em * 0.8;
            title.overflow = TextOverflow::Ellipsis;
        }
        if self.minimized {
            r.children.truncate(2);
        } else if let Some(picker) = self.picker.clone() {
            // Drop any underlying single-line context strips, hide the transcript
            // text, and remove the Transcript surface part while the chooser owns
            // the pane so picker text is never treated as a scrollable document
            // and clicks/wheel never reach underlying links or selections.
            r.children.truncate(7);
            if let Some(NodeData::TextMarkdown(tm)) = r.children.get_mut(5).map(|n| &mut n.data) {
                tm.content.clear();
                tm.bounds = Rect::new(0.0, 0.0, 0.0, 0.0);
            }
            r.surface
                .parts
                .retain(|p| p.kind != PortalPartKind::Transcript);
            let pane = r.output_pane;
            let inset = t.content_inset_px.clamp(1.0, (pane.width / 4.0).max(1.0));
            nodes.push(line(pane, t.surface_container_high));
            nodes.push(line(
                Rect::new(pane.x, pane.y, pane.width, hairline),
                t.outline_variant_color,
            ));
            let mut bg_hit = drawer_hit_node(pane, "picker_bg", false);
            if let NodeData::HitRegion(hr) = &mut bg_hit.data {
                hr.accepts_pointer = true;
            }
            nodes.push(bg_hit);
            let search_h = (em * 2.2).min(pane.height);
            let search_rect = Rect::new(pane.x, pane.y, pane.width, search_h);
            nodes.push(line(search_rect, t.surface_container_low));
            nodes.push(line(
                Rect::new(pane.x, pane.y + search_h - hairline, pane.width, hairline),
                t.outline_variant_color,
            ));
            let matches = self.picker_matches(&picker.query);
            let selected_idx = if matches.is_empty() {
                0
            } else {
                picker.selected.min(matches.len() - 1)
            };
            let count_w = (em * 4.5).min(pane.width * 0.25);
            let query_label = if picker.query.is_empty() {
                "Search conversations… (↑/↓ · Enter · Esc)".to_string()
            } else {
                format!("Search: {}▍", picker.query)
            };
            let lh = em * 1.35;
            nodes.push(drawer_text(
                query_label,
                Rect::new(
                    pane.x + inset,
                    pane.y + ((search_h - lh) * 0.5).max(0.0),
                    (pane.width - inset * 2.0 - count_w).max(1.0),
                    lh,
                ),
                if picker.query.is_empty() {
                    muted
                } else {
                    on_surface
                },
                em * 0.92,
                TextAlign::Start,
            ));
            nodes.push(drawer_text(
                format!("{}/{}", matches.len(), self.tabs.len()),
                Rect::new(
                    pane.x + pane.width - inset - count_w,
                    pane.y + ((search_h - lh) * 0.5).max(0.0),
                    count_w,
                    lh,
                ),
                muted,
                em * 0.85,
                TextAlign::End,
            ));
            let list_y = pane.y + search_h;
            let list_h = (pane.height - search_h).max(0.0);
            let row_h = (em * 2.8).max(28.0 * scale);
            if matches.is_empty() {
                nodes.push(drawer_text(
                    "No matching conversations".into(),
                    Rect::new(
                        pane.x + inset,
                        list_y + inset,
                        (pane.width - inset * 2.0).max(1.0),
                        lh,
                    ),
                    muted,
                    em * 0.9,
                    TextAlign::Start,
                ));
            } else if list_h >= row_h * 0.5 {
                let visible = ((list_h / row_h).floor() as usize).max(1);
                let start = if selected_idx >= visible {
                    selected_idx + 1 - visible
                } else {
                    0
                };
                for (slot, (_, tid, project, topic, agent, unread)) in
                    matches.iter().enumerate().skip(start).take(visible)
                {
                    let ry = list_y + (slot - start) as f32 * row_h;
                    let row_rect =
                        Rect::new(pane.x, ry, pane.width, row_h.min(list_y + list_h - ry));
                    let is_sel = slot == selected_idx;
                    let tip = format!("{project} · {topic} · {agent}");
                    self.controls.push((row_rect, Select(*tid), Some(tip)));
                    if is_sel {
                        nodes.push(line(row_rect, t.primary_container_color));
                    }
                    nodes.push(drawer_hit_node(row_rect, &format!("pick:{tid}"), true));
                    let dot_pad = if *unread {
                        let d = (em * 0.42).max(5.0 * scale);
                        nodes.push(solid_node(
                            SceneId::new(),
                            primary,
                            Rect::new(pane.x + inset, ry + em * 0.5, d, d),
                            Some(d * 0.5),
                        ));
                        em * 0.8
                    } else {
                        0.0
                    };
                    let fg = if is_sel {
                        t.on_primary_container_color
                    } else {
                        on_surface
                    };
                    let sub_fg = if is_sel {
                        t.on_primary_container_color
                    } else {
                        muted
                    };
                    let title_text = if is_sel || Some(*tid) == self.active {
                        format!("**{project}**")
                    } else {
                        project.clone()
                    };
                    nodes.push(drawer_text(
                        title_text,
                        Rect::new(
                            pane.x + inset + dot_pad,
                            ry + em * 0.15,
                            (pane.width - inset * 2.0 - dot_pad).max(1.0),
                            em * 1.35,
                        ),
                        fg,
                        em * 0.95,
                        TextAlign::Start,
                    ));
                    let subtitle = if project == topic {
                        agent.clone()
                    } else {
                        format!("{topic} · {agent}")
                    };
                    nodes.push(drawer_text(
                        subtitle,
                        Rect::new(
                            pane.x + inset + dot_pad,
                            ry + em * 1.45,
                            (pane.width - inset * 2.0 - dot_pad).max(1.0),
                            em * 1.15,
                        ),
                        sub_fg,
                        em * 0.82,
                        TextAlign::Start,
                    ));
                    nodes.push(line(
                        Rect::new(
                            pane.x,
                            ry + row_rect.height - hairline,
                            pane.width,
                            hairline,
                        ),
                        t.outline_variant_color,
                    ));
                }
            }
        } else if let Some(preview) = self.preview
            && Some(preview.tile_id) == self.active
            && let Some(turn) = match preview.speaker {
                OutputKind::Viewer => state.latest_viewer_turn.as_ref(),
                OutputKind::Assistant => state.latest_assistant_turn.as_ref(),
            }
        {
            // Expanded local latest-turn preview: replace the transcript body
            // with the full retained formatted message and show Quote + Close bar.
            // Shrink Transcript surface part below the bar so bar labels stay
            // fixed while only the preview body scrolls.
            r.children.truncate(7);
            let pane = r.output_pane;
            let bar_h = (em * 2.2).max(24.0 * scale).min(pane.height);
            let preview_body_pane = Rect::new(
                pane.x,
                pane.y + bar_h,
                pane.width,
                (pane.height - bar_h).max(0.0),
            );
            if let Some(NodeData::SolidColor(bg)) = r.children.get_mut(4).map(|n| &mut n.data) {
                bg.bounds = preview_body_pane;
            }
            if let Some(part) = r
                .surface
                .parts
                .iter_mut()
                .find(|p| p.kind == PortalPartKind::Transcript)
            {
                part.bounds = preview_body_pane;
            }
            let bar_rect = Rect::new(pane.x, pane.y, pane.width, bar_h);
            let inset = t.content_inset_px.clamp(1.0, (pane.width / 4.0).max(1.0));
            nodes.push(line(bar_rect, t.surface_container_high));
            nodes.push(line(
                Rect::new(pane.x, pane.y + bar_h - hairline, pane.width, hairline),
                t.outline_variant_color,
            ));
            let btn_w = (em * 5.2).max(52.0 * scale).min(pane.width * 0.25);
            let close_rect = Rect::new(pane.x + pane.width - btn_w, pane.y, btn_w, bar_h);
            let quote_rect = Rect::new(
                (close_rect.x - btn_w).max(pane.x),
                pane.y,
                btn_w.min(close_rect.x - pane.x),
                bar_h,
            );
            let title = match preview.speaker {
                OutputKind::Viewer => "**Latest message · You**",
                OutputKind::Assistant => "**Latest message · Assistant**",
            };
            let lh = em * 1.35;
            nodes.push(drawer_text(
                title.into(),
                Rect::new(
                    pane.x + inset,
                    pane.y + ((bar_h - lh) * 0.5).max(0.0),
                    (quote_rect.x - pane.x - inset * 1.5).max(1.0),
                    lh,
                ),
                on_surface,
                em * 0.9,
                TextAlign::Start,
            ));
            add_btn(
                &mut nodes,
                quote_rect,
                Quote(Some(preview.speaker)),
                "preview_quote",
                "Quote".into(),
                state.interaction_enabled,
                false,
                false,
            );
            add_btn(
                &mut nodes,
                close_rect,
                ClosePreview,
                "preview_close",
                "Close · Esc".into(),
                true,
                false,
                false,
            );
            if let Some(NodeData::TextMarkdown(tm)) = r.children.get_mut(5).map(|n| &mut n.data) {
                tm.content =
                    format_turn_preview_markdown(preview.speaker, turn, t.timestamp_granularity);
                tm.bounds = Rect::new(
                    r.output_content.x,
                    pane.y + bar_h + inset,
                    r.output_content.width,
                    (pane.height - bar_h - inset * 2.0).max(0.0),
                );
                tm.overflow = TextOverflow::Clip;
            }
        } else {
            for entry in &r.context_previews {
                let tag = match entry.speaker {
                    OutputKind::Viewer => "viewer",
                    OutputKind::Assistant => "assistant",
                };
                self.controls.push((
                    entry.rect,
                    OpenPreview(entry.speaker),
                    Some("Expand latest message".into()),
                ));
                nodes.push(drawer_hit_node(entry.rect, &format!("preview:{tag}"), true));
                if state.interaction_enabled {
                    self.controls.push((
                        entry.quote_rect,
                        Quote(Some(entry.speaker)),
                        Some("Quote into draft".into()),
                    ));
                }
                nodes.push(drawer_hit_node(
                    entry.quote_rect,
                    &format!("quote:{tag}"),
                    state.interaction_enabled,
                ));
            }
        }
        r.children.extend(nodes);
        if self.minimized {
            r.surface
                .parts
                .retain(|p| matches!(p.kind, PortalPartKind::Frame | PortalPartKind::Header));
            if let Some(hit) = r.composer.as_mut() {
                hit.accepts_focus = false;
                hit.accepts_composer_input = false;
                hit.accepts_pointer = false;
                hit.bounds = Rect::new(0., 0., 0., 0.);
            }
        }
        if let Some(header) = r
            .surface
            .parts
            .iter_mut()
            .find(|p| p.kind == PortalPartKind::Header)
        {
            header.bounds.height = strip;
        }
        r.root.children = r.children.iter().map(|n| n.id).collect();
    }
}

impl PortalDriver {
    pub(crate) fn drawer_settings_open(&self) -> bool {
        !self.drawer.closed && self.drawer.settings
    }

    pub(crate) fn drawer_picker_open(&self) -> bool {
        !self.drawer.closed && self.drawer.picker.is_some()
    }

    pub(crate) fn drawer_preview_open(&self) -> bool {
        !self.drawer.closed && self.drawer.preview.is_some()
    }

    pub(crate) fn drawer_preview_speaker(&self) -> Option<OutputKind> {
        (!self.drawer.closed)
            .then_some(self.drawer.preview.map(|p| p.speaker))
            .flatten()
    }

    pub(crate) fn ensure_drawer_expanded(&mut self, scene: &mut SceneGraph) {
        if self.drawer.minimized {
            self.drawer.minimized = false;
            self.drawer.dirty = true;
            self.sync_drawer(scene, self.now_wall_us());
        }
    }

    pub(crate) fn take_pending_preview_restore(&mut self) -> Option<PreviewRestore> {
        self.drawer.pending_preview_restore.take()
    }

    /// Append typed/IME characters to the open Ctrl+K picker query and repaint.
    pub(crate) fn drawer_picker_input(&mut self, scene: &mut SceneGraph, text: &str) -> bool {
        let Some(picker) = self.drawer.picker.as_mut() else {
            return false;
        };
        let mut changed = false;
        for c in text.chars() {
            if c.is_control() {
                continue;
            }
            if picker.query.len() + c.len_utf8() > PICKER_MAX_QUERY_BYTES {
                break;
            }
            picker.query.push(c);
            changed = true;
        }
        if changed {
            picker.selected = 0;
            self.drawer.dirty = true;
            self.sync_drawer(scene, self.now_wall_us());
        }
        true
    }

    /// Open the expanded local latest-turn preview for `speaker` on the active
    /// conversation, saving its exact scroll offset and follow-tail anchor.
    pub(crate) fn open_drawer_preview(
        &mut self,
        scene: &mut SceneGraph,
        speaker: OutputKind,
        was_composer_focused: bool,
    ) -> bool {
        let Some(tile_id) = self.active_conversation() else {
            return false;
        };
        if self.quote_source(tile_id, Some(speaker)).is_none() {
            return false;
        }
        let (saved_scroll, saved_follow_tail, saved_composer) = match self.drawer.preview {
            Some(existing) if existing.tile_id == tile_id => (
                existing.saved_scroll,
                existing.saved_follow_tail,
                existing.was_composer_focused,
            ),
            _ => (
                scene.tile_scroll_offset_local(tile_id),
                scene
                    .overlay
                    .tile_follow_tail_at_tail
                    .get(&tile_id)
                    .copied(),
                was_composer_focused,
            ),
        };
        self.drawer.picker = None;
        self.drawer.settings = false;
        self.drawer.minimized = false;
        self.drawer.preview = Some(PreviewState {
            tile_id,
            speaker,
            saved_scroll,
            saved_follow_tail,
            was_composer_focused: saved_composer,
        });
        self.drawer.dirty = true;
        self.sync_drawer(scene, self.now_wall_us());
        let _ = scene.set_tile_scroll_offset_local(tile_id, 0.0, 0.0);
        scene.set_tile_follow_tail_at_tail(tile_id, false);
        scene.bump_geometry_epoch();
        true
    }

    /// Close the expanded local preview and return the saved scroll position so
    /// the caller can synchronize both scene and `InputProcessor::scroll_state`.
    pub(crate) fn close_drawer_preview(
        &mut self,
        scene: &mut SceneGraph,
    ) -> Option<PreviewRestore> {
        let preview = self.drawer.preview.take()?;
        let restore = PreviewRestore {
            tile_id: preview.tile_id,
            speaker: preview.speaker,
            scroll: preview.saved_scroll,
            follow_tail: preview.saved_follow_tail,
            was_composer_focused: preview.was_composer_focused,
        };
        let _ =
            scene.set_tile_scroll_offset_local(restore.tile_id, restore.scroll.0, restore.scroll.1);
        match restore.follow_tail {
            Some(at_tail) => {
                scene
                    .overlay
                    .tile_follow_tail_at_tail
                    .insert(restore.tile_id, at_tail);
            }
            None => {
                scene
                    .overlay
                    .tile_follow_tail_at_tail
                    .remove(&restore.tile_id);
            }
        }
        self.drawer.last_scrolled_up = Some((restore.tile_id, restore.follow_tail == Some(false)));
        self.drawer.dirty = true;
        self.sync_drawer(scene, self.now_wall_us());
        scene.bump_geometry_epoch();
        Some(restore)
    }

    fn quote_source(&self, tile_id: SceneId, speaker: Option<OutputKind>) -> Option<String> {
        let key = self.key_for_tile(tile_id)?;
        let hub = self.lock_hub()?;
        let portal = hub.get(&key)?;
        let unit = match speaker {
            Some(OutputKind::Assistant) => portal.transcript.back(),
            Some(OutputKind::Viewer) => portal.replies.back(),
            None => portal.transcript.back().or_else(|| portal.replies.back()),
        }?;
        Some(unit.text.clone())
    }

    /// Format the original retained Markdown of `speaker`'s latest turn (or
    /// latest assistant turn, falling back to viewer) as an editable blockquote.
    /// Scoped strictly to `tile_id`'s owning session; sends no MCP messages.
    pub(crate) fn quote_markdown(
        &self,
        tile_id: SceneId,
        speaker: Option<OutputKind>,
    ) -> Option<String> {
        let source = self.quote_source(tile_id, speaker)?;
        let quoted = format_quoted_markdown(&source);
        (!quoted.is_empty()).then_some(quoted)
    }

    /// Re-render the active conversation whenever backscroll flips so compact
    /// latest-turn context strips appear/disappear locally with zero agent calls.
    pub(crate) fn sync_scroll_context(&mut self, scene: &mut SceneGraph) {
        self.sync_scroll_context_at(scene, self.now_wall_us());
    }

    pub(super) fn sync_scroll_context_at(&mut self, scene: &mut SceneGraph, now_us: u64) {
        let Some(id) = self.active_conversation() else {
            return;
        };
        if self.drawer.minimized || self.drawer.picker.is_some() || self.drawer.preview.is_some() {
            return;
        }
        let scrolled_up = scene.overlay.tile_follow_tail_at_tail.get(&id) == Some(&false);
        if self.drawer.last_scrolled_up == Some((id, scrolled_up)) {
            return;
        }
        self.drawer.last_scrolled_up = Some((id, scrolled_up));
        if let Some(key) = self.key_for_tile(id) {
            self.render(&key, scene, now_us);
        }
    }

    pub(crate) fn drawer_action_for_interaction_id(
        &self,
        interaction_id: &str,
    ) -> Option<DrawerAction> {
        let rest = interaction_id.strip_prefix(DRAWER_ID_PREFIX)?;
        if let Some(tab_id) = rest
            .strip_prefix("tab:")
            .or_else(|| rest.strip_prefix("pick:"))
        {
            return self
                .drawer
                .tabs
                .iter()
                .find(|t| t.id.to_string() == tab_id)
                .map(|t| DrawerAction::Select(t.id));
        }
        match rest {
            "next" => Some(DrawerAction::TogglePicker),
            "settings" => Some(DrawerAction::Settings),
            "minimize" => Some(DrawerAction::Minimize),
            "close" => Some(DrawerAction::Close),
            "smaller" => Some(DrawerAction::Smaller),
            "larger" => Some(DrawerAction::Larger),
            "compact" => Some(DrawerAction::Compact),
            "fill" => Some(DrawerAction::Fill),
            "quote" => Some(DrawerAction::Quote(None)),
            "reset" => Some(DrawerAction::Reset),
            "preview:viewer" => Some(DrawerAction::OpenPreview(OutputKind::Viewer)),
            "preview:assistant" => Some(DrawerAction::OpenPreview(OutputKind::Assistant)),
            "quote:viewer" => Some(DrawerAction::Quote(Some(OutputKind::Viewer))),
            "quote:assistant" => Some(DrawerAction::Quote(Some(OutputKind::Assistant))),
            "preview_close" => Some(DrawerAction::ClosePreview),
            "preview_quote" => self
                .drawer
                .preview
                .map(|p| DrawerAction::Quote(Some(p.speaker))),
            _ => None,
        }
    }

    pub(super) fn restore_drawer(&mut self, saved: DrawerPlacement) {
        let d = &mut self.drawer;
        if let Some(tab) = d
            .tabs
            .iter()
            .find(|t| self.entries.get(&t.key).and_then(|e| e.incarnation) == Some(saved.selected))
        {
            d.active = Some(tab.id);
        }
        d.expanded = Some(saved.bounds);
        d.closed = saved.closed;
        d.minimized = saved.minimized;
    }

    pub(super) fn observe_conversation(&mut self, key: &PortalKey, incarnation: u64) {
        let Some(id) = self.entries.get(key).and_then(|e| e.tile_scene_id) else {
            return;
        };
        let Ok(hub) = self.portals.hub.lock() else {
            return;
        };
        if hub.incarnation(key) != Some(incarnation) {
            return;
        }
        let Some(portal) = hub.get(key) else { return };
        let d = &mut self.drawer;
        let outputs = portal.published_outputs;
        let new_output = if let Some(tab) = d.tabs.iter_mut().find(|t| t.id == id) {
            let new = outputs > tab.outputs;
            tab.outputs = outputs;
            tab.topic.clone_from(&portal.display_name);
            new
        } else {
            d.tabs.push(Conversation {
                key: key.clone(),
                id,
                project: portal.project.clone(),
                topic: portal.display_name.clone(),
                outputs,
                unread: false,
            });
            outputs > 0
        };
        d.dirty = true;
        if d.active.is_none() || (d.closed && new_output) {
            d.active = Some(id);
            if new_output {
                d.closed = false;
                d.minimized = false;
            }
        }
        if new_output
            && (d.active != Some(id) || d.minimized)
            && let Some(tab) = d.tabs.iter_mut().find(|t| t.id == id)
        {
            tab.unread = true;
        }
    }

    pub(super) fn sync_drawer(&mut self, scene: &mut SceneGraph, now: u64) {
        let (px_scale, work_area) = (self.px_scale(), self.work_area);
        let d = &mut self.drawer;
        let n = d.tabs.len();
        d.tabs.retain(|t| {
            scene.tiles.contains_key(&t.id)
                && self.entries.get(&t.key).and_then(|e| e.tile_scene_id) == Some(t.id)
        });
        if d.preview
            .is_some_and(|p| !d.tabs.iter().any(|t| t.id == p.tile_id))
        {
            d.preview = None;
        }
        if d.tabs.len() != n {
            d.dirty = true;
        }
        if !d.dirty {
            return;
        }
        d.dirty = false;
        let Some(tab) = d
            .tabs
            .iter()
            .find(|t| Some(t.id) == d.active)
            .or_else(|| d.tabs.first())
        else {
            *d = Drawer::default();
            scene.overlay.drawer_tooltip = None;
            scene.overlay.portal_compact_line_height = None;
            return;
        };
        let id = tab.id;
        let key = tab.key.clone();
        d.active = Some(id);
        for tab in &mut d.tabs {
            if tab.id != id || d.closed {
                scene.overlay.parked_portals.insert(tab.id);
            } else {
                tab.unread &= d.minimized;
                scene.overlay.parked_portals.remove(&tab.id);
            }
        }
        scene.overlay.portal_compact_line_height =
            d.compact_line_height(&self.entries[&key].tokens);
        if d.closed {
            scene.overlay.drawer_tooltip = None;
        }
        scene.bump_geometry_epoch();
        let mut rect = d
            .bounds(scene)
            .unwrap_or_else(|| fresh_portal_bounds(scene, px_scale, work_area));
        d.expanded = Some(rect);
        if let Ok(mut hub) = self.portals.hub.lock() {
            hub.drawer = self.entries[&key]
                .incarnation
                .map(|selected| DrawerPlacement {
                    selected,
                    bounds: rect,
                    closed: d.closed,
                    minimized: d.minimized,
                });
        }
        if d.closed {
            return;
        }
        if d.minimized {
            rect.height = rect
                .height
                .min(self.entries[&key].tokens.header_font_size_px * 4.3);
        }
        let tile = scene.tiles.get_mut(&id).expect("live drawer tab");
        tile.bounds = rect;
        self.render(&key, scene, now);
    }

    pub(crate) fn active_conversation(&self) -> Option<SceneId> {
        (!self.drawer.closed)
            .then_some(self.drawer.active)
            .flatten()
    }

    pub(crate) fn drawer_pointer(
        &mut self,
        scene: &mut SceneGraph,
        event: &tze_hud_input::PointerEvent,
        hit: &tze_hud_scene::HitResult,
    ) -> Option<DrawerAction> {
        use tze_hud_input::PointerEventKind;
        use tze_hud_scene::HitResult;
        let id = self.active_conversation();
        let over_tile = id.is_some_and(|active| {
            matches!(
                hit,
                HitResult::TileHit { tile_id } | HitResult::NodeHit { tile_id, .. }
                    if *tile_id == active
            )
        });
        if event.kind == PointerEventKind::Move {
            let next_tip = if over_tile
                && let Some(active) = id
                && let Some(b) = scene.tiles.get(&active).map(|t| t.bounds)
                && let Some((rect, _, Some(tip))) = self
                    .drawer
                    .controls
                    .iter()
                    .find(|(rect, _, _)| rect.contains_point(event.x - b.x, event.y - b.y))
            {
                Some((
                    active,
                    tip.clone(),
                    Rect::new(b.x + rect.x, b.y + rect.y, rect.width, rect.height),
                ))
            } else {
                None
            };
            if scene.overlay.drawer_tooltip != next_tip {
                scene.overlay.drawer_tooltip = next_tip;
                scene.bump_geometry_epoch();
            }
            return None;
        }
        let down = event.kind == PointerEventKind::Down;
        if !down && event.kind != PointerEventKind::Up {
            return None;
        }
        let press = self.drawer.press.take();
        let id = id?;
        if !over_tile {
            return None;
        }
        let b = scene.tiles.get(&id)?.bounds;
        let (_, action, _) = self
            .drawer
            .controls
            .iter()
            .find(|(rect, _, _)| rect.contains_point(event.x - b.x, event.y - b.y))?;
        if down {
            self.drawer.press = Some((id, *action));
            None
        } else {
            (press == Some((id, *action))).then_some(*action)
        }
    }

    pub(crate) fn drawer_action(
        &mut self,
        scene: &mut SceneGraph,
        action: DrawerAction,
    ) -> Option<SceneId> {
        use DrawerAction::*;
        let d = &mut self.drawer;
        d.remember(scene);
        let index = d.tabs.iter().position(|t| Some(t.id) == d.active)?;
        let mut focus = false;
        let restore_preview = |d: &mut Drawer, scene: &mut SceneGraph| {
            if let Some(preview) = d.preview.take() {
                let restore = PreviewRestore {
                    tile_id: preview.tile_id,
                    speaker: preview.speaker,
                    scroll: preview.saved_scroll,
                    follow_tail: preview.saved_follow_tail,
                    was_composer_focused: preview.was_composer_focused,
                };
                let _ = scene.set_tile_scroll_offset_local(
                    restore.tile_id,
                    restore.scroll.0,
                    restore.scroll.1,
                );
                match restore.follow_tail {
                    Some(at_tail) => {
                        scene
                            .overlay
                            .tile_follow_tail_at_tail
                            .insert(restore.tile_id, at_tail);
                    }
                    None => {
                        scene
                            .overlay
                            .tile_follow_tail_at_tail
                            .remove(&restore.tile_id);
                    }
                }
                d.pending_preview_restore = Some(restore);
            }
        };
        match action {
            Select(_) | Next | Previous | First | Last => {
                restore_preview(d, scene);
                let next = match action {
                    Select(id) => d.tabs.iter().position(|t| t.id == id)?,
                    Previous => (index + d.tabs.len() - 1) % d.tabs.len(),
                    First => 0,
                    Last => d.tabs.len() - 1,
                    _ => (index + 1) % d.tabs.len(),
                };
                d.active = Some(d.tabs[next].id);
                d.tabs[next].unread = false;
                // Selecting shows the drawer; only the answer chord can
                // select while it is closed.
                d.closed = false;
                d.minimized = false;
                d.settings = false;
                d.picker = None;
                focus = true;
            }
            Close => {
                restore_preview(d, scene);
                d.closed = true;
                d.settings = false;
                d.picker = None;
            }
            Minimize => {
                restore_preview(d, scene);
                d.minimized = !d.minimized;
                d.settings = false;
                d.picker = None;
            }
            Settings => {
                d.settings = !d.settings;
                d.minimized = false;
                d.picker = None;
            }
            Smaller => d.zoom = (d.zoom - 1).max(-2),
            Larger => d.zoom = (d.zoom + 1).min(4),
            Compact => d.compact = !d.compact,
            Fill => {
                d.expanded = Some(if let Some(old) = d.restore.take() {
                    old
                } else {
                    d.restore = d.expanded;
                    scene.display_area
                });
            }
            Reset => {
                d.zoom = 0;
                d.compact = false;
                d.restore = None;
                d.expanded = None;
            }
            TogglePicker => {
                if let Some(old) = d.picker.take() {
                    d.minimized = old.was_minimized;
                    focus = !d.minimized;
                } else {
                    restore_preview(d, scene);
                    let was_minimized = d.minimized;
                    d.minimized = false;
                    d.settings = false;
                    d.picker = Some(PickerState {
                        query: String::new(),
                        selected: index,
                        was_minimized,
                    });
                }
            }
            ClosePicker => {
                if let Some(old) = d.picker.take() {
                    d.minimized = old.was_minimized;
                    focus = !d.minimized;
                }
            }
            PickerMove(delta) => {
                if let Some(picker) = d.picker.as_ref() {
                    let count = d.picker_matches(&picker.query).len();
                    if count > 0
                        && let Some(picker) = d.picker.as_mut()
                    {
                        let cur = picker.selected.min(count - 1) as isize;
                        let next = (cur + delta as isize).rem_euclid(count as isize) as usize;
                        picker.selected = next;
                    }
                }
            }
            PickerJump(to_end) => {
                if let Some(picker) = d.picker.as_ref() {
                    let count = d.picker_matches(&picker.query).len();
                    if let Some(picker) = d.picker.as_mut() {
                        picker.selected = if to_end { count.saturating_sub(1) } else { 0 };
                    }
                }
            }
            PickerBackspace => {
                if let Some(picker) = d.picker.as_mut()
                    && picker.query.pop().is_some()
                {
                    picker.selected = 0;
                }
            }
            PickerSpace => {
                if let Some(picker) = d.picker.as_mut()
                    && picker.query.len() < PICKER_MAX_QUERY_BYTES
                {
                    picker.query.push(' ');
                    picker.selected = 0;
                }
            }
            PickerAccept => {
                let picked = d.picker.as_ref().and_then(|picker| {
                    let matches = d.picker_matches(&picker.query);
                    matches
                        .get(picker.selected.min(matches.len().saturating_sub(1)))
                        .map(|m| m.1)
                });
                if let Some(tid) = picked {
                    d.picker = None;
                    d.minimized = false;
                    d.settings = false;
                    d.closed = false;
                    if let Some(tab) = d.tabs.iter_mut().find(|t| t.id == tid) {
                        tab.unread = false;
                    }
                    d.active = Some(tid);
                    focus = true;
                }
            }
            OpenPreview(_) | ClosePreview | Quote(_) => {
                // Handled by dedicated PortalDriver / WinitApp methods that own
                // scroll-state and composer-draft coordination.
                return None;
            }
        }
        d.dirty = true;
        self.sync_drawer(scene, self.now_wall_us());
        self.active_conversation().filter(|_| focus)
    }
}
