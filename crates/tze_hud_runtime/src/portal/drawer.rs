//! One local viewport over independent, session-owned portal leases.
//! A tab label is presentation only. Every action carries the live tile id.
use super::*;
use tze_hud_portal::render::{chrome_text_node as text, solid_node};
use tze_hud_scene::{NodeData, PortalPartKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum DrawerAction {
    Select(SceneId),
    Next,
    Previous,
    Minimize,
    Close,
    Settings,
    Smaller,
    Larger,
    Compact,
    Fill,
    Reset,
}

#[derive(Default)]
pub(super) struct Drawer {
    tabs: Vec<Conversation>,
    active: Option<SceneId>,
    closed: bool,
    minimized: bool,
    expanded: Option<Rect>,
    restore: Option<Rect>,
    controls: Vec<(Rect, DrawerAction)>,
    press: Option<(SceneId, DrawerAction)>,
    dirty: bool,
    settings: bool,
    compact: bool,
    zoom: i8,
}

struct Conversation {
    key: PortalKey,
    id: SceneId,
    project: String,
    topic: String,
    outputs: u64,
    unread: bool,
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
                self.dirty |= old.width != rect.width || old.height != rect.height;
            }
            self.expanded = Some(rect)
        }
    }
    pub(super) fn style(&self, t: &mut PortalVisualTokens) {
        let em = t.header_font_size_px;
        t.header_height_px = em * if self.settings { 6.8 } else { 4.3 };
        let factor = 1. + f32::from(self.zoom) * 0.1;
        t.transcript_font_size_px *= factor;
        t.composer_font_size_px *= factor;
        if self.compact {
            t.content_inset_px *= 0.5;
            t.section_gap_px *= 0.5;
        }
    }

    // Layout returns the same rectangles used by pointer dispatch. The top band
    // alone belongs to the drag recognizer, including over the active tab.
    pub(super) fn decorate(
        &mut self,
        key: &PortalKey,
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
        let em = t
            .header_font_size_px
            .min(size.width / 16.)
            .min(size.height / 5.)
            .max(1.);
        let strip = em * 1.25;
        let height = 3. * em;
        let width = size.width;
        self.controls.clear();
        let mut nodes = Vec::new();
        let line = |bounds, color| solid_node(SceneId::new(), color, bounds, None);
        let color = t.header_text_color;
        let accent = t.unread_indicator_color;
        let control = em * 2.5;
        let free = width - control * 4.;
        let count = ((free / (em * 10.)).floor() as usize).clamp(1, self.tabs.len());
        let first = (index / count) * count;
        let tab_width = free / count as f32;
        for (i, tab) in self.tabs.iter().skip(first).take(count).enumerate() {
            let x = i as f32 * tab_width;
            let selected = Some(tab.id) == self.active;
            let rect = Rect::new(x, strip, tab_width, height);
            self.controls.push((rect, DrawerAction::Select(tab.id)));
            let label = if selected && !tab.unread {
                format!("▸ {}", tab.project)
            } else if tab.unread {
                format!("• {}", tab.project)
            } else {
                tab.project.clone()
            };
            let row = |y| Rect::new(x + em * 0.35, y, tab_width - em * 0.6, em * 1.4);
            let title_color = if selected || tab.unread {
                accent
            } else {
                color
            };
            nodes.push(text(label, row(strip), title_color, em));
            let agent = tze_hud_scene::scope::owner_agent(&tab.key.agent);
            nodes.push(text(
                if tab.project == tab.topic {
                    agent.to_string()
                } else {
                    format!("{} · {agent}", tab.topic)
                },
                row(strip + em * 1.4),
                color,
                em * 0.86,
            ));
            if selected {
                nodes.push(line(
                    Rect::new(x, strip + height - em * 0.16, tab_width, em * 0.16),
                    accent,
                ))
            }
        }
        use DrawerAction::*;
        let mut button = |rect: Rect, action, label: &str| {
            self.controls.push((rect, action));
            nodes.push(text(
                label.into(),
                Rect::new(
                    rect.x + em * 0.28,
                    rect.y + em * 0.6,
                    rect.width - em * 0.28,
                    em * 1.6,
                ),
                color,
                em,
            ));
        };
        for (i, (action, label)) in [
            (Next, "›"),
            (Settings, "Aa"),
            (Minimize, if self.minimized { "+" } else { "−" }),
        ]
        .into_iter()
        .enumerate()
        {
            button(
                Rect::new(free + i as f32 * control, strip, control, height),
                action,
                label,
            );
        }
        if self.settings {
            let w = width / 5.;
            for (i, (action, label)) in [
                (Smaller, "A−"),
                (Larger, "A+"),
                (Compact, if self.compact { "Normal" } else { "Compact" }),
                (
                    Fill,
                    if self.restore.is_some() {
                        "Restore"
                    } else {
                        "Fill"
                    },
                ),
                (Reset, "Reset"),
            ]
            .into_iter()
            .enumerate()
            {
                button(
                    Rect::new(i as f32 * w, strip + height, w, em * 2.5),
                    action,
                    label,
                )
            }
        }
        nodes.push(line(
            Rect::new(width * 0.5 - em * 1.2, em * 0.55, em * 2.4, em * 0.16),
            color,
        ));
        // Replace the standalone renderer's title, retaining its background.
        if let NodeData::TextMarkdown(title) = &mut r.children[1].data {
            title.bounds = Rect::new(em * 0.4, 0., width * 0.46, strip);
            title.font_size_px = em * 0.8;
        }
        if self.minimized {
            r.children.truncate(2);
        }
        r.children.extend(nodes);
        if self.minimized {
            r.surface
                .parts
                .retain(|p| matches!(p.kind, PortalPartKind::Frame | PortalPartKind::Header));
            if let Some(hit) = r.composer.as_mut() {
                hit.accepts_focus = false;
                hit.accepts_composer_input = false;
                hit.bounds = Rect::new(0., strip, width, height);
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
        let d = &mut self.drawer;
        let n = d.tabs.len();
        d.tabs.retain(|t| {
            scene.tiles.contains_key(&t.id)
                && self.entries.get(&t.key).and_then(|e| e.tile_scene_id) == Some(t.id)
        });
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
        scene.bump_geometry_epoch();
        let mut rect = d
            .bounds(scene)
            .unwrap_or_else(|| fresh_portal_bounds(scene));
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
        scene: &SceneGraph,
        event: &tze_hud_input::PointerEvent,
        hit: &tze_hud_scene::HitResult,
    ) -> Option<DrawerAction> {
        use tze_hud_input::PointerEventKind;
        use tze_hud_scene::HitResult;
        let down = event.kind == PointerEventKind::Down;
        if !down && event.kind != PointerEventKind::Up {
            return None;
        }
        let press = self.drawer.press.take();
        let id = self.active_conversation()?;
        match hit {
            HitResult::TileHit { tile_id } | HitResult::NodeHit { tile_id, .. }
                if *tile_id == id => {}
            _ => return None,
        }
        let b = scene.tiles.get(&id)?.bounds;
        let (_, action) = self
            .drawer
            .controls
            .iter()
            .find(|(rect, _)| rect.contains_point(event.x - b.x, event.y - b.y))?;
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
        match action {
            Select(_) | Next | Previous => {
                let next = match action {
                    Select(id) => d.tabs.iter().position(|t| t.id == id)?,
                    Previous => (index + d.tabs.len() - 1) % d.tabs.len(),
                    _ => (index + 1) % d.tabs.len(),
                };
                d.active = Some(d.tabs[next].id);
                d.tabs[next].unread = false;
                d.minimized = false;
                d.settings = false;
                focus = true;
            }
            Close => {
                d.closed = true;
                d.settings = false;
            }
            Minimize => {
                d.minimized = !d.minimized;
                d.settings = false;
            }
            Settings => {
                d.settings = !d.settings;
                d.minimized = false;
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
        }
        d.dirty = true;
        self.sync_drawer(scene, self.now_wall_us());
        self.active_conversation().filter(|_| focus)
    }
}
