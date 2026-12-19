//! Portal OUTPUT reading (hud-ljhku.2): HTTPS link activation, drag / double /
//! triple-click selection, Ctrl+C, the fenced-block copy button, keyboard
//! stops and the cursor the pointer shows.
//!
//! Pure runtime-local state over the compositor's shaped
//! [`PortalDocumentLayout`]; nothing here reaches an agent. The caller performs
//! the returned [`ReadingEffect`]s (browser handoff, clipboard write) outside
//! scene guards and draws [`OutputReading::decor`].
//!
//! Positions are tile-local pixels; `scroll_y` is the OUTPUT scroll offset.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tze_hud_scene::{
    LinkFeedbackState, LinkFeedbackTarget, PortalCopyButton, PortalDocumentLayout,
    PortalReadingDecor, Rect, SceneId,
};

use crate::PortalCursor;

/// Press-to-drag threshold off Windows (`SM_CXDRAG`/`SM_CYDRAG` default).
const DEFAULT_DRAG_THRESHOLD_PX: f32 = 4.0;
/// Multi-click interval off Windows (`GetDoubleClickTime` default).
const DEFAULT_MULTI_CLICK: Duration = Duration::from_millis(500);
/// The card rate limit: one launch per link per two seconds.
const LINK_REPEAT: Duration = Duration::from_secs(2);
/// How long a code-block Copy button shows "Copied" / "Copy failed".
pub const COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1500);
/// Cadence of edge-drag auto-scroll ticks while held outside OUTPUT.
pub const EDGE_SCROLL_INTERVAL: Duration = Duration::from_millis(50);

/// Signed lines to scroll for one edge-drag tick (`0` inside the viewport).
/// Negative scrolls up (pointer above top), positive scrolls down (pointer
/// below bottom): `1 + floor(distance / line_height)`, capped at the
/// viewport's line count.
pub fn edge_scroll_lines(viewport: Rect, line_height: f32, y: f32) -> i32 {
    let lh = line_height.max(1.0);
    let (sign, dist) = if y < viewport.y {
        (-1, viewport.y - y)
    } else if y > viewport.y + viewport.height {
        (1, y - (viewport.y + viewport.height))
    } else {
        return 0;
    };
    if !dist.is_finite() {
        return 0;
    }
    let cap = (viewport.height / lh).floor().max(1.0);
    let lines = (1.0 + (dist / lh).floor()).min(cap) as i32;
    sign * lines
}

fn edge_scroll_step_lines(layout: &PortalDocumentLayout, scroll_y: f32, y: f32) -> i32 {
    let lines = edge_scroll_lines(layout.viewport, layout.line_height, y);
    let max_scroll = (layout.height - layout.viewport.height).max(0.0);
    if (lines < 0 && scroll_y > 0.0) || (lines > 0 && scroll_y < max_scroll) {
        lines
    } else {
        0
    }
}

fn remap_byte(
    old: &PortalDocumentLayout,
    new: &PortalDocumentLayout,
    byte: usize,
) -> Option<usize> {
    let text = old.content.as_ref();
    if byte > text.len() || !text.is_char_boundary(byte) {
        return None;
    }
    if let Some(ch) = text[byte..].chars().next() {
        old.remap_range(new, (byte, byte + ch.len_utf8()))
            .map(|(s, _)| s)
    } else if let Some(ch) = text[..byte].chars().next_back() {
        old.remap_range(new, (byte - ch.len_utf8(), byte))
            .map(|(_, e)| e)
    } else {
        None
    }
}

/// What lies under the pointer in OUTPUT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ReadingTarget {
    /// Inside OUTPUT but not on text.
    Blank,
    /// On drawn text at this byte.
    Text(usize),
    /// On link `index`.
    Link(usize),
    /// On the copy button of fenced block `index`.
    CopyButton(usize),
}

/// A keyboard stop inside OUTPUT.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReadingStop {
    Link(usize),
    CopyButton(usize),
}

/// Work the caller performs after releasing scene guards.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ReadingEffect {
    /// Hand this link of `tile` to the link worker.
    Open { tile: SceneId, href: Arc<str> },
    /// Write this plain text to the clipboard.
    Copy(String),
}

/// An OUTPUT selection, anchored to plain-text bytes of the current layout.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Selection {
    pub tile: SceneId,
    pub anchor: usize,
    pub head: usize,
    /// The view was following the tail when the selection began.
    pub resume_tail: bool,
}

impl Selection {
    pub fn range(&self) -> (usize, usize) {
        (self.anchor.min(self.head), self.anchor.max(self.head))
    }
}

#[derive(Clone, Copy, Debug)]
struct Press {
    tile: SceneId,
    origin: (f32, f32),
    last_pos: (f32, f32),
    byte: usize,
    unit: Option<(usize, usize)>,
    target: ReadingTarget,
    clicks: u8,
    shift: bool,
    dragging: bool,
    edge_tick_at: Option<Instant>,
}

/// Outcome of a pointer event, for the caller's focus and repaint decisions.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ReadingOutcome {
    /// The event was an OUTPUT reading interaction (consume it).
    pub handled: bool,
    /// A selection now exists that did not before (take keyboard focus).
    pub selection_started: bool,
    /// A press cleared this selection (resume the tail if it began there).
    pub cleared: Option<Selection>,
    pub effect: Option<ReadingEffect>,
}

/// Outcome of one edge-drag auto-scroll step.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct EdgeScrollTick {
    /// Scroll offset or drawn reading decoration changed.
    pub changed: bool,
    /// A selection now exists that did not before (take keyboard focus).
    pub selection_started: bool,
}

/// All OUTPUT reading state for one runtime.
#[derive(Debug)]
pub struct OutputReading {
    pub selection: Option<Selection>,
    pub focus: Option<(SceneId, ReadingStop)>,
    hover: Option<(SceneId, ReadingTarget, (f32, f32))>,
    press: Option<Press>,
    last_anchor: Option<(SceneId, usize)>,
    last_click: Option<(Instant, (f32, f32), SceneId, u8)>,
    launched: HashMap<(SceneId, Arc<str>), Instant>,
    copied: Option<(SceneId, usize, bool, Instant)>,
    pub drag_threshold_px: f32,
    pub multi_click: Duration,
}

impl Default for OutputReading {
    fn default() -> Self {
        Self {
            selection: None,
            focus: None,
            hover: None,
            press: None,
            last_anchor: None,
            last_click: None,
            launched: HashMap::new(),
            copied: None,
            drag_threshold_px: DEFAULT_DRAG_THRESHOLD_PX,
            multi_click: DEFAULT_MULTI_CLICK,
        }
    }
}

/// Document coordinates of a tile-local point, `None` outside the viewport.
fn doc_point(
    layout: &PortalDocumentLayout,
    scroll_y: f32,
    (x, y): (f32, f32),
) -> Option<(f32, f32)> {
    let v = layout.viewport;
    (x >= v.x && x < v.x + v.width && y >= v.y && y < v.y + v.height)
        .then_some((x - v.x, y - v.y + scroll_y))
}

/// The block whose rows contain document offset `y`.
fn block_at_y(layout: &PortalDocumentLayout, y: f32) -> Option<usize> {
    let row = layout.row_at(y)?;
    let start = layout.rows[row].0;
    let end = layout
        .rows
        .get(row + 1)
        .map_or(layout.content.len(), |r| r.0);
    layout
        .reading
        .code_blocks
        .iter()
        .position(|&(s, e)| s < end.max(start + 1) && e >= start)
}

/// Hit-test OUTPUT: copy button, then link, then text, else blank (`None`
/// outside the viewport).
fn target_at(layout: &PortalDocumentLayout, scroll_y: f32, p: (f32, f32)) -> Option<ReadingTarget> {
    let (x, y) = doc_point(layout, scroll_y, p)?;
    for i in 0..layout.reading.code_blocks.len() {
        if layout
            .copy_button_rect(i, scroll_y)
            .is_some_and(|r| r.contains_point(p.0, p.1))
        {
            return Some(ReadingTarget::CopyButton(i));
        }
    }
    Some(match layout.glyph_at(x, y) {
        Some(byte) => layout
            .link_at(byte)
            .map_or(ReadingTarget::Text(byte), ReadingTarget::Link),
        None => ReadingTarget::Blank,
    })
}

/// Cursor for an OUTPUT target: I-beam over text, hand over links and buttons.
fn reading_cursor(target: Option<ReadingTarget>) -> PortalCursor {
    match target {
        Some(ReadingTarget::Text(_)) => PortalCursor::Text,
        Some(ReadingTarget::Link(_) | ReadingTarget::CopyButton(_)) => PortalCursor::Pointer,
        Some(ReadingTarget::Blank) | None => PortalCursor::Default,
    }
}

impl OutputReading {
    /// Selected plain text of `tile`, if any.
    pub fn selected_text(&self, tile: SceneId, layout: &PortalDocumentLayout) -> Option<String> {
        let sel = self.selection.filter(|s| s.tile == tile)?;
        let (s, e) = sel.range();
        layout
            .content
            .get(s..e)
            .filter(|t| !t.is_empty())
            .map(str::to_owned)
    }

    /// Characters selected (0 when none).
    pub fn selection_chars(&self, tile: SceneId, layout: &PortalDocumentLayout) -> usize {
        self.selected_text(tile, layout)
            .map_or(0, |t| t.chars().count())
    }

    /// The portal whose OUTPUT the pointer is over.
    pub fn hover_tile(&self) -> Option<SceneId> {
        self.hover.map(|h| h.0)
    }

    /// Current hover target of `tile`.
    fn hover(&self, tile: SceneId) -> Option<ReadingTarget> {
        self.hover.filter(|h| h.0 == tile).map(|h| h.1)
    }

    /// Cursor while the pointer is over `tile`'s OUTPUT (I-beam while dragging).
    pub fn cursor(&self, tile: SceneId) -> PortalCursor {
        if self.press.is_some_and(|p| p.tile == tile && p.dragging) {
            return PortalCursor::Text;
        }
        reading_cursor(self.hover(tile))
    }

    fn admit_launch(&mut self, tile: SceneId, href: &Arc<str>, now: Instant) -> bool {
        let key = (tile, href.clone());
        if self
            .launched
            .get(&key)
            .is_some_and(|t| now.saturating_duration_since(*t) < LINK_REPEAT)
        {
            return false;
        }
        self.launched
            .retain(|_, t| now.saturating_duration_since(*t) < LINK_REPEAT);
        self.launched.insert(key, now);
        true
    }

    fn open(
        &mut self,
        tile: SceneId,
        layout: &PortalDocumentLayout,
        link: usize,
        now: Instant,
    ) -> Option<ReadingEffect> {
        let href = layout.reading.links.get(link)?.href.clone();
        self.admit_launch(tile, &href, now)
            .then_some(ReadingEffect::Open { tile, href })
    }

    fn copy_block(
        &mut self,
        tile: SceneId,
        layout: &PortalDocumentLayout,
        block: usize,
        now: Instant,
    ) -> Option<ReadingEffect> {
        let (s, e) = *layout.reading.code_blocks.get(block)?;
        self.copied = Some((tile, block, true, now + COPY_FEEDBACK_DURATION));
        layout
            .content
            .get(s..e)
            .map(|t| ReadingEffect::Copy(t.to_owned()))
    }

    /// Record whether the clipboard write for the latest code-block copy succeeded.
    pub fn finish_copy(&mut self, ok: bool, now: Instant) -> bool {
        if let Some((_, _, succeeded, until)) = self.copied.as_mut() {
            let changed = *succeeded != ok;
            *succeeded = ok;
            *until = now + COPY_FEEDBACK_DURATION;
            changed
        } else {
            false
        }
    }

    /// Expiry deadline for the active "Copied"/"Copy failed" pill feedback.
    pub fn next_copy_feedback_expiry(&self) -> Option<Instant> {
        self.copied.map(|(_, _, _, until)| until)
    }

    /// Clear expired "Copied"/"Copy failed" feedback; returns whether state changed.
    pub fn expire_copy_feedback(&mut self, now: Instant) -> bool {
        if self.copied.is_some_and(|(_, _, _, until)| now >= until) {
            self.copied = None;
            true
        } else {
            false
        }
    }

    /// Track hover without a press (cursor, underline, hint, copy button).
    pub(super) fn pointer_hover(
        &mut self,
        tile: Option<SceneId>,
        layout: Option<&PortalDocumentLayout>,
        scroll_y: f32,
        p: (f32, f32),
    ) {
        self.hover = tile
            .zip(layout)
            .and_then(|(t, l)| Some((t, target_at(l, scroll_y, p)?, p)));
        if self.copied.is_some_and(|(t, b, _, _)| {
            !self.button_shown(t, b, layout.filter(|_| tile == Some(t)), scroll_y)
        }) {
            self.copied = None;
        }
    }

    fn button_shown(
        &self,
        tile: SceneId,
        block: usize,
        layout: Option<&PortalDocumentLayout>,
        scroll_y: f32,
    ) -> bool {
        self.focus == Some((tile, ReadingStop::CopyButton(block)))
            || layout
                .zip(self.hover.filter(|h| h.0 == tile))
                .is_some_and(|(l, h)| {
                    doc_point(l, scroll_y, h.2).and_then(|(_, y)| block_at_y(l, y)) == Some(block)
                })
    }

    /// Primary press inside OUTPUT. `None` target (outside) ends nothing.
    #[allow(clippy::too_many_arguments)]
    pub fn pointer_down(
        &mut self,
        tile: SceneId,
        layout: &PortalDocumentLayout,
        scroll_y: f32,
        p: (f32, f32),
        shift: bool,
        now: Instant,
        at_tail: bool,
    ) -> ReadingOutcome {
        let Some(target) = target_at(layout, scroll_y, p) else {
            return ReadingOutcome::default();
        };
        self.pointer_hover(Some(tile), Some(layout), scroll_y, p);
        let mut out = ReadingOutcome {
            handled: true,
            ..Default::default()
        };
        if matches!(target, ReadingTarget::CopyButton(_)) {
            self.press = Some(Press {
                tile,
                origin: p,
                last_pos: p,
                byte: 0,
                unit: None,
                target,
                clicks: 1,
                shift: false,
                dragging: false,
                edge_tick_at: None,
            });
            return out;
        }
        let (dx, dy) = doc_point(layout, scroll_y, p).unwrap_or_default();
        let byte = layout.byte_at(dx, dy);
        // Shift+click extends from the active selection's anchor, or from the
        // last plain press in this OUTPUT; with neither, it acts as a plain click.
        let shift_anchor = shift
            .then(|| {
                self.selection
                    .filter(|s| s.tile == tile)
                    .map(|s| s.anchor)
                    .or_else(|| self.last_anchor.filter(|(t, _)| *t == tile).map(|(_, b)| b))
            })
            .flatten();
        if let Some(anchor) = shift_anchor {
            let old = self.selection.take();
            let had = old.is_some();
            let resume_tail = old.map_or(at_tail, |s| s.resume_tail);
            self.press = Some(Press {
                tile,
                origin: p,
                last_pos: p,
                byte: anchor,
                unit: None,
                target,
                clicks: 1,
                shift: true,
                dragging: false,
                edge_tick_at: None,
            });
            if byte != anchor {
                self.selection = Some(Selection {
                    tile,
                    anchor,
                    head: byte,
                    resume_tail,
                });
                out.selection_started = !had;
            } else {
                out.cleared = old;
            }
            return out;
        }
        let clicks = match self.last_click {
            Some((t, at, last_tile, n))
                if last_tile == tile
                    && now.saturating_duration_since(t) <= self.multi_click
                    && (at.0 - p.0).abs() <= self.drag_threshold_px
                    && (at.1 - p.1).abs() <= self.drag_threshold_px =>
            {
                n % 3 + 1
            }
            _ => 1,
        };
        self.last_click = Some((now, p, tile, clicks));
        let unit = (!matches!(target, ReadingTarget::Link(_)) && clicks >= 2).then(|| {
            if clicks == 2 {
                layout.word_at(byte)
            } else {
                layout.paragraph_at(byte)
            }
        });
        self.press = Some(Press {
            tile,
            origin: p,
            last_pos: p,
            byte,
            unit,
            target,
            clicks,
            shift: false,
            dragging: false,
            edge_tick_at: None,
        });
        let old = self.selection.take();
        let had = old.is_some();
        let resume_tail = old.map_or(at_tail, |s| s.resume_tail);
        if let Some((s, e)) = unit {
            if s < e {
                self.selection = Some(Selection {
                    tile,
                    anchor: s,
                    head: e,
                    resume_tail,
                });
                out.selection_started = !had;
                self.last_anchor = Some((tile, s));
            } else {
                self.last_anchor = Some((tile, byte));
            }
        } else {
            self.last_anchor = Some((tile, byte));
        }
        if self.selection.is_none() {
            out.cleared = old;
        }
        out
    }

    /// No selection, focus, hover or press: nothing to draw.
    pub(super) fn is_idle(&self) -> bool {
        self.selection.is_none()
            && self.focus.is_none()
            && self.hover.is_none()
            && self.press.is_none()
    }

    /// The OUTPUT tile a press began on, while it is held.
    pub fn press_tile(&self) -> Option<SceneId> {
        self.press.map(|p| p.tile)
    }

    /// Next scheduled edge-drag scroll tick, `None` when idle or inside OUTPUT.
    pub fn next_edge_scroll(&self) -> Option<Instant> {
        self.press.and_then(|p| p.edge_tick_at)
    }

    /// Cancel an in-progress press (capture loss, safe mode, external focus
    /// loss), stopping any edge scroll while keeping the selection made so far.
    pub fn cancel_press(&mut self) {
        self.press = None;
    }

    fn update_drag_selection(
        &mut self,
        press: &Press,
        layout: &PortalDocumentLayout,
        scroll_y: f32,
        p: (f32, f32),
        at_tail: bool,
    ) -> bool {
        let v = layout.viewport;
        let x = (p.0 - v.x).clamp(0.0, v.width);
        let y = (p.1 - v.y).clamp(0.0, v.height) + scroll_y;
        let at_byte = layout.byte_at(x, y);
        let (anchor, head) = match press.unit {
            Some((us, ue)) => {
                let (ts, te) = if press.clicks == 2 {
                    layout.word_at(at_byte)
                } else {
                    layout.paragraph_at(at_byte)
                };
                if ts < us {
                    (ue, ts)
                } else if te > ue {
                    (us, te)
                } else {
                    (us, ue)
                }
            }
            None => (press.byte, at_byte),
        };
        let had = self.selection.is_some();
        let resume_tail = self.selection.map_or(at_tail, |s| s.resume_tail);
        self.selection = (head != anchor).then_some(Selection {
            tile: press.tile,
            anchor,
            head,
            resume_tail,
        });
        !had && self.selection.is_some()
    }

    fn sync_edge_tick(
        press: &mut Press,
        layout: Option<&PortalDocumentLayout>,
        scroll_y: f32,
        now: Instant,
    ) {
        let can_scroll = press.dragging
            && layout.is_some_and(|l| edge_scroll_step_lines(l, scroll_y, press.last_pos.1) != 0);
        if can_scroll {
            if press.edge_tick_at.is_none() {
                press.edge_tick_at = Some(now + EDGE_SCROLL_INTERVAL);
            }
        } else {
            press.edge_tick_at = None;
        }
    }

    /// Pointer motion while pressed; past the drag threshold a press selects
    /// (and a link press no longer opens). Returns whether it was handled.
    pub fn pointer_move(
        &mut self,
        layout: Option<&PortalDocumentLayout>,
        scroll_y: f32,
        p: (f32, f32),
        now: Instant,
        at_tail: bool,
    ) -> ReadingOutcome {
        let Some(mut press) = self.press else {
            return ReadingOutcome::default();
        };
        press.last_pos = p;
        let mut out = ReadingOutcome {
            handled: true,
            ..Default::default()
        };
        if !press.dragging
            && ((press.origin.0 - p.0).abs() > self.drag_threshold_px
                || (press.origin.1 - p.1).abs() > self.drag_threshold_px)
            && !matches!(press.target, ReadingTarget::CopyButton(_))
            && (press.clicks == 1 || press.shift || !matches!(press.target, ReadingTarget::Link(_)))
        {
            press.dragging = true;
        }
        if press.dragging
            && let Some(layout) = layout
        {
            out.selection_started =
                self.update_drag_selection(&press, layout, scroll_y, p, at_tail);
        }
        Self::sync_edge_tick(&mut press, layout, scroll_y, now);
        self.press = Some(press);
        out
    }

    /// If an edge-drag scroll tick is due at `now`, return `(tile, delta_y)`
    /// for the caller to scroll. Disarms when no longer outside or at an end.
    pub fn due_edge_scroll(
        &mut self,
        layout: &PortalDocumentLayout,
        scroll_y: f32,
        now: Instant,
    ) -> Option<(SceneId, f32)> {
        let press = self.press.as_mut()?;
        let due = press.edge_tick_at?;
        if now < due {
            return None;
        }
        let lines = edge_scroll_step_lines(layout, scroll_y, press.last_pos.1);
        if lines == 0 {
            press.edge_tick_at = None;
            return None;
        }
        Some((press.tile, lines as f32 * layout.line_height.max(1.0)))
    }

    /// Finish one edge-drag scroll step after applying the scroll: update the
    /// selection head to the new scroll offset and either schedule the next
    /// 50 ms step or disarm at the transcript boundary. Returns `selection_started`.
    pub fn finish_edge_scroll(
        &mut self,
        layout: &PortalDocumentLayout,
        new_scroll_y: f32,
        moved: bool,
        now: Instant,
        at_tail: bool,
    ) -> bool {
        let Some(mut press) = self.press else {
            return false;
        };
        let started =
            self.update_drag_selection(&press, layout, new_scroll_y, press.last_pos, at_tail);
        let more = moved && edge_scroll_step_lines(layout, new_scroll_y, press.last_pos.1) != 0;
        press.edge_tick_at = more.then_some(now + EDGE_SCROLL_INTERVAL);
        self.press = Some(press);
        started
    }

    /// Primary release: a link opens on the first release of a press that
    /// stayed within the threshold; the copy button copies on release over it.
    pub fn pointer_up(
        &mut self,
        layout: Option<&PortalDocumentLayout>,
        scroll_y: f32,
        p: (f32, f32),
        now: Instant,
    ) -> ReadingOutcome {
        let Some(press) = self.press.take() else {
            return ReadingOutcome::default();
        };
        let mut out = ReadingOutcome {
            handled: true,
            ..Default::default()
        };
        let Some(layout) = layout else {
            return out;
        };
        let released = target_at(layout, scroll_y, p);
        match press.target {
            ReadingTarget::Link(i) if !press.dragging && !press.shift && press.clicks == 1 => {
                out.effect = self.open(press.tile, layout, i, now);
            }
            ReadingTarget::CopyButton(i) if released == Some(press.target) => {
                out.effect = self.copy_block(press.tile, layout, i, now);
            }
            _ => {}
        }
        out
    }

    /// Primary press anywhere outside OUTPUT: like a browser, it clears the
    /// selection and leaves reading focus, so a stale selection never takes
    /// a later Ctrl+C meant for the composer. Returns the cleared selection.
    pub(super) fn press_outside(&mut self) -> Option<Selection> {
        self.focus = None;
        self.press = None;
        self.selection.take()
    }

    /// Re-resolve hover from the pointer's stored point against the current
    /// layout and scroll, so a reshape or scroll never leaves it naming a
    /// different link than the one under the pointer.
    pub(super) fn rehover(&mut self, tile: SceneId, layout: &PortalDocumentLayout, scroll_y: f32) {
        if let Some((t, _, p)) = self.hover.filter(|h| h.0 == tile) {
            self.hover = target_at(layout, scroll_y, p).map(|target| (t, target, p));
        }
    }

    /// Ctrl+C: the selected plain text.
    pub fn copy(&self, tile: SceneId, layout: &PortalDocumentLayout) -> Option<ReadingEffect> {
        self.selected_text(tile, layout).map(ReadingEffect::Copy)
    }

    /// Ctrl+A: select all retained OUTPUT of `tile`. Returns whether a new
    /// selection started (so the caller can hold follow-tail).
    pub fn select_all(
        &mut self,
        tile: SceneId,
        layout: &PortalDocumentLayout,
        at_tail: bool,
    ) -> bool {
        if layout.content.is_empty() {
            return false;
        }
        let had = self.selection.is_some();
        let resume_tail = self.selection.map_or(at_tail, |s| s.resume_tail);
        self.selection = Some(Selection {
            tile,
            anchor: 0,
            head: layout.content.len(),
            resume_tail,
        });
        !had
    }

    /// Esc, innermost first: the selection, then a reading stop. Returns the
    /// cleared selection (its `resume_tail`) or `None` when nothing cleared.
    pub fn escape(&mut self) -> Option<Option<Selection>> {
        if let Some(sel) = self.selection.take() {
            return Some(Some(sel));
        }
        self.focus.take().map(|_| None)
    }

    /// Keyboard stops of OUTPUT visible at `scroll_y`, in reading order.
    pub fn stops(layout: &PortalDocumentLayout, scroll_y: f32) -> Vec<ReadingStop> {
        let visible = |byte: usize| {
            layout
                .rows
                .iter()
                .rposition(|(b, _)| *b <= byte)
                .is_some_and(|r| {
                    let top = layout.rows[r].1 - scroll_y;
                    top >= 0.0 && top + layout.line_height <= layout.viewport.height + 0.5
                })
        };
        let mut stops: Vec<(usize, ReadingStop)> = layout
            .reading
            .links
            .iter()
            .enumerate()
            .filter(|(_, l)| visible(l.start))
            .map(|(i, l)| (l.start, ReadingStop::Link(i)))
            .collect();
        stops.extend(
            (0..layout.reading.code_blocks.len())
                .filter(|&i| layout.copy_button_rect(i, scroll_y).is_some())
                .map(|i| (layout.reading.code_blocks[i].0, ReadingStop::CopyButton(i))),
        );
        stops.sort_by_key(|(b, _)| *b);
        stops.into_iter().map(|(_, s)| s).collect()
    }

    /// Tab / Shift+Tab inside OUTPUT. `entering` allows a forward Tab with no
    /// current stop to enter the first one. Returns `false` when the move
    /// leaves OUTPUT (the caller continues ordinary traversal).
    pub fn tab(
        &mut self,
        tile: SceneId,
        layout: &PortalDocumentLayout,
        scroll_y: f32,
        reverse: bool,
        entering: bool,
    ) -> bool {
        let stops = Self::stops(layout, scroll_y);
        let current = self
            .focus
            .filter(|f| f.0 == tile)
            .and_then(|f| stops.iter().position(|s| *s == f.1));
        let next = match (current, reverse) {
            (None, false) if entering => stops.first().copied(),
            (None, _) => None,
            (Some(i), false) => stops.get(i + 1).copied(),
            (Some(i), true) => i.checked_sub(1).map(|i| stops[i]),
        };
        self.copied = None;
        self.focus = next.map(|s| (tile, s));
        next.is_some()
    }

    /// Enter on a focused stop.
    pub fn activate(
        &mut self,
        tile: SceneId,
        layout: &PortalDocumentLayout,
        now: Instant,
    ) -> Option<ReadingEffect> {
        match self.focus.filter(|f| f.0 == tile)?.1 {
            ReadingStop::Link(i) => self.open(tile, layout, i, now),
            ReadingStop::CopyButton(i) => self.copy_block(tile, layout, i, now),
        }
    }

    /// Carry the selection and stops across a reshaped document; returns the
    /// selection if it was dropped because its text left the transcript.
    pub fn remap(
        &mut self,
        tile: SceneId,
        old: &PortalDocumentLayout,
        new: &PortalDocumentLayout,
    ) -> Option<Selection> {
        if old.content != new.content || old.reading.links != new.reading.links {
            // A focused link or copy button keeps focus while the same text
            // (and href) is still there, at its shifted position.
            if let Some((t, stop)) = self.focus.filter(|f| f.0 == tile) {
                self.focus = Self::remap_stop(stop, old, new).map(|stop| (t, stop));
            }
            if self.copied.is_some_and(|c| c.0 == tile) {
                self.copied = None;
            }
            if let Some((t, anchor)) = self.last_anchor.filter(|a| a.0 == tile) {
                self.last_anchor = remap_byte(old, new, anchor).map(|b| (t, b));
            }
            if let Some(mut press) = self
                .press
                .filter(|p| p.tile == tile && !matches!(p.target, ReadingTarget::CopyButton(_)))
            {
                let remapped_byte = remap_byte(old, new, press.byte);
                let remapped_unit = match press.unit {
                    Some((us, ue)) if us < ue => old.remap_range(new, (us, ue)).map(Some),
                    Some((us, _)) => remap_byte(old, new, us).map(|b| Some((b, b))),
                    None => Some(None),
                };
                if let (Some(byte), Some(unit)) = (remapped_byte, remapped_unit) {
                    press.byte = byte;
                    press.unit = unit;
                    self.press = Some(press);
                } else {
                    self.press = None;
                }
            }
        }
        let sel = self.selection.filter(|s| s.tile == tile)?;
        let backwards = sel.head < sel.anchor;
        match old.remap_range(new, sel.range()) {
            Some((s, e)) => {
                let (anchor, head) = if backwards { (e, s) } else { (s, e) };
                self.selection = Some(Selection {
                    anchor,
                    head,
                    ..sel
                });
                None
            }
            None => self.selection.take(),
        }
    }

    fn remap_stop(
        stop: ReadingStop,
        old: &PortalDocumentLayout,
        new: &PortalDocumentLayout,
    ) -> Option<ReadingStop> {
        match stop {
            ReadingStop::Link(i) => {
                let link = old.reading.links.get(i)?;
                let (s, e) = old.remap_range(new, (link.start, link.end))?;
                new.reading
                    .links
                    .iter()
                    .position(|l| l.start == s && l.end == e && l.href == link.href)
                    .map(ReadingStop::Link)
            }
            ReadingStop::CopyButton(i) => {
                let range = *old.reading.code_blocks.get(i)?;
                let range = old.remap_range(new, range)?;
                new.reading
                    .code_blocks
                    .iter()
                    .position(|b| *b == range)
                    .map(ReadingStop::CopyButton)
            }
        }
    }

    /// Forget everything about tiles that no longer show OUTPUT (cleared,
    /// reclaimed, dismissed or owner-hidden). Returns a dropped selection.
    pub fn retain(&mut self, mut live: impl FnMut(SceneId) -> bool) -> Option<Selection> {
        if self.focus.is_some_and(|f| !live(f.0)) {
            self.focus = None;
        }
        if self.hover.is_some_and(|h| !live(h.0)) {
            self.hover = None;
        }
        if self.press.is_some_and(|p| !live(p.tile)) {
            self.press = None;
        }
        if self.last_anchor.is_some_and(|a| !live(a.0)) {
            self.last_anchor = None;
        }
        if self.copied.is_some_and(|c| !live(c.0)) {
            self.copied = None;
        }
        self.launched.retain(|k, _| live(k.0));
        self.selection
            .filter(|s| !live(s.tile))
            .and_then(|_| self.selection.take())
    }

    /// The link whose underline and hint show: keyboard focus, else hover.
    fn shown_link(&self, tile: SceneId) -> Option<usize> {
        match (self.focus.filter(|f| f.0 == tile), self.hover(tile)) {
            (Some((_, ReadingStop::Link(i))), _) => Some(i),
            (_, Some(ReadingTarget::Link(i))) => Some(i),
            _ => None,
        }
    }

    /// Host the hover hint shows for `tile` (the admin `link_hint`).
    pub fn link_hint(&self, tile: SceneId, layout: &PortalDocumentLayout) -> Option<String> {
        layout.reading.links.get(self.shown_link(tile)?)?.host()
    }

    /// What the compositor draws for `tile`.
    /// `feedback` is the newest pressed link's state, drawn in its hint when
    /// that link of `tile` is the shown one.
    pub fn decor(
        &self,
        tile: SceneId,
        layout: &PortalDocumentLayout,
        scroll_y: f32,
        feedback: Option<&(LinkFeedbackTarget, LinkFeedbackState)>,
    ) -> PortalReadingDecor {
        let selection = self.selection.filter(|s| s.tile == tile).map(|s| s.range());
        let link = self
            .shown_link(tile)
            .and_then(|i| layout.reading.links.get(i));
        let hint_feedback = link.and_then(|l| match feedback? {
            (LinkFeedbackTarget::PortalLink { tile: t, href }, state)
                if *t == tile && *href == l.href =>
            {
                Some(*state)
            }
            _ => None,
        });
        let hint = link.and_then(|l| {
            let host = l.host()?;
            let shown = hint_feedback.map_or(host.chars().count(), |f| f.label().chars().count());
            let last = *layout.range_rects(l.start, l.end).last()?;
            let v = layout.viewport;
            let h = layout.line_height.max(1.0);
            // Estimated label width: about 0.6 em per character plus padding.
            let w = (h * (0.45 * shown as f32 + 1.0)).min(v.width);
            let below = v.y + last.y + last.height - scroll_y;
            let y = if below + h <= v.y + v.height {
                below
            } else {
                below - last.height - h
            };
            let x = (v.x + last.x).min(v.x + v.width - w).max(v.x);
            Some((host, Rect::new(x, y, w, h)))
        });
        let copy_button = (0..layout.reading.code_blocks.len())
            .find(|&b| self.button_shown(tile, b, Some(layout), scroll_y))
            .and_then(|block| {
                let state = self
                    .copied
                    .filter(|(t, b, _, _)| *t == tile && *b == block)
                    .map(|(_, _, ok, _)| ok);
                Some(PortalCopyButton {
                    block,
                    bounds: layout.copy_button_rect(block, scroll_y)?,
                    copied: state == Some(true),
                    failed: state == Some(false),
                    focused: self.focus == Some((tile, ReadingStop::CopyButton(block))),
                })
            });
        PortalReadingDecor {
            selection,
            link: link.map(|l| (l.start, l.end)),
            link_focused: matches!(self.focus, Some((t, ReadingStop::Link(_))) if t == tile),
            hint,
            hint_feedback,
            copy_button,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tze_hud_scene::types::{FontFamily, TextAlign, TextOverflow};
    use tze_hud_scene::{PortalGlyph, PortalLink, PortalReadingLayout, Rgba, TextMarkdownNode};

    /// Monospace fixture: 10 px per byte, 20 px rows, viewport at the tile origin.
    fn layout(text: &str) -> PortalDocumentLayout {
        let (mut rows, mut glyphs, mut row_glyphs, mut start) = (vec![], vec![], vec![], 0);
        for (i, line) in text.split('\n').enumerate() {
            rows.push((start, i as f32 * 20.0));
            row_glyphs.push(glyphs.len() as u32);
            for (j, c) in line.char_indices() {
                let b = (start + j) as u32;
                glyphs.push(PortalGlyph {
                    start: b,
                    end: b + c.len_utf8() as u32,
                    x: j as f32 * 10.0,
                    w: 10.0,
                });
            }
            start += line.len() + 1;
        }
        PortalDocumentLayout {
            node_id: SceneId::new(),
            signature: [0; 32],
            source: TextMarkdownNode {
                content: text.into(),
                bounds: Rect::new(0.0, 0.0, 400.0, 200.0),
                font_size_px: 14.0,
                font_family: FontFamily::SystemSansSerif,
                color: Rgba::WHITE,
                background: None,
                alignment: TextAlign::Start,
                overflow: TextOverflow::Clip,
                color_runs: Box::new([]),
            },
            tile_size: (400.0, 200.0),
            font_scale: 1.0,
            content: text.into(),
            height: rows.len() as f32 * 20.0,
            viewport: Rect::new(0.0, 0.0, 400.0, 200.0),
            line_height: 20.0,
            rows: rows.into(),
            reading: PortalReadingLayout {
                glyphs: glyphs.into(),
                row_glyphs: row_glyphs.into(),
                ..Default::default()
            },
        }
    }

    /// "see docs here" with "docs" linked, then two more lines and a block.
    fn doc() -> PortalDocumentLayout {
        let mut l = layout("see docs here\nline two\nline three\n\nls -la");
        l.reading.links = vec![PortalLink {
            start: 4,
            end: 8,
            href: "https://example.com/a".into(),
        }]
        .into();
        l.reading.code_blocks = vec![(35, 41)].into();
        l
    }

    const LINK: (f32, f32) = (55.0, 5.0);

    fn click(
        r: &mut OutputReading,
        t: SceneId,
        l: &PortalDocumentLayout,
        p: (f32, f32),
        now: Instant,
    ) -> ReadingOutcome {
        r.pointer_down(t, l, 0.0, p, false, now, true);
        r.pointer_up(Some(l), 0.0, p, now)
    }

    #[test]
    fn link_click_within_threshold_opens_once_on_release() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        let down = r.pointer_down(t, &l, 0.0, LINK, false, now, true);
        assert_eq!(down.effect, None, "nothing opens on press");
        r.pointer_move(Some(&l), 0.0, (LINK.0 + 3.0, LINK.1 + 3.0), now, true);
        let up = r.pointer_up(Some(&l), 0.0, (LINK.0 + 3.0, LINK.1 + 3.0), now);
        assert_eq!(
            up.effect,
            Some(ReadingEffect::Open {
                tile: t,
                href: "https://example.com/a".into()
            })
        );
        assert!(r.selection.is_none());
    }

    #[test]
    fn link_press_past_threshold_selects_and_opens_nothing() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        r.pointer_down(t, &l, 0.0, LINK, false, now, true);
        let moved = r.pointer_move(Some(&l), 0.0, (LINK.0 + 30.0, LINK.1), now, true);
        assert!(moved.selection_started);
        assert_eq!(
            r.pointer_up(Some(&l), 0.0, (LINK.0 + 30.0, LINK.1), now)
                .effect,
            None
        );
        assert_eq!(r.selected_text(t, &l).as_deref(), Some("cs "));
    }

    #[test]
    fn double_click_on_a_link_opens_once_and_selects_nothing() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        assert!(click(&mut r, t, &l, LINK, now).effect.is_some());
        let second = click(&mut r, t, &l, LINK, now + Duration::from_millis(150));
        assert_eq!(second.effect, None);
        assert!(r.selection.is_none());
    }

    #[test]
    fn same_href_within_two_seconds_launches_once() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        assert!(click(&mut r, t, &l, LINK, now).effect.is_some());
        let later = now + Duration::from_millis(1_500);
        assert_eq!(
            click(&mut r, t, &l, LINK, later).effect,
            None,
            "rate limited"
        );
        let after = now + Duration::from_millis(2_100);
        assert!(click(&mut r, t, &l, LINK, after).effect.is_some());
    }

    #[test]
    fn double_and_triple_click_select_word_and_paragraph() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        let word = (25.0, 25.0); // "line two" → "line"
        click(&mut r, t, &l, word, now);
        let d = r.pointer_down(
            t,
            &l,
            0.0,
            word,
            false,
            now + Duration::from_millis(100),
            true,
        );
        assert!(d.selection_started);
        assert_eq!(r.selected_text(t, &l).as_deref(), Some("line"));
        r.pointer_up(Some(&l), 0.0, word, now);
        r.pointer_down(
            t,
            &l,
            0.0,
            word,
            false,
            now + Duration::from_millis(200),
            true,
        );
        assert_eq!(
            r.selected_text(t, &l).as_deref(),
            Some("see docs here\nline two\nline three")
        );
    }

    #[test]
    fn drag_across_three_lines_copies_exactly_that_text() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        r.pointer_down(t, &l, 0.0, (0.0, 5.0), false, now, true);
        r.pointer_move(Some(&l), 0.0, (40.0, 45.0), now, true);
        r.pointer_up(Some(&l), 0.0, (40.0, 45.0), now);
        assert_eq!(
            r.copy(t, &l),
            Some(ReadingEffect::Copy("see docs here\nline two\nline".into()))
        );
        assert_eq!(r.selection_chars(t, &l), 27);
    }

    #[test]
    fn selection_follows_its_text_and_clears_when_evicted() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        r.pointer_down(t, &l, 0.0, (2.0, 25.0), false, now, true);
        r.pointer_move(Some(&l), 0.0, (82.0, 25.0), now, true);
        let appended = layout("see docs here\nline two\nline three\n\nls -la\nmore");
        assert_eq!(r.remap(t, &l, &appended), None);
        assert_eq!(r.selected_text(t, &appended).as_deref(), Some("line two"));
        let trimmed = layout("line two\nline three");
        assert_eq!(r.remap(t, &appended, &trimmed), None);
        assert_eq!(r.selected_text(t, &trimmed).as_deref(), Some("line two"));
        let evicted = layout("line three\nnew");
        let dropped = r.remap(t, &trimmed, &evicted).expect("dropped");
        assert!(dropped.resume_tail, "began at the tail");
        assert_eq!(r.selection_chars(t, &evicted), 0);
    }

    #[test]
    fn escape_clears_selection_then_focus_and_retain_clears_dead_tiles() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        r.pointer_down(t, &l, 0.0, (2.0, 25.0), false, now, false);
        r.pointer_move(Some(&l), 0.0, (82.0, 25.0), now, false);
        assert!(r.tab(t, &l, 0.0, false, true));
        assert_eq!(
            r.escape(),
            Some(Some(Selection {
                tile: t,
                anchor: 14,
                head: 22,
                resume_tail: false
            }))
        );
        assert_eq!(r.escape(), Some(None), "then the focused stop");
        assert_eq!(r.escape(), None, "nothing left: the outer Esc proceeds");
        r.pointer_down(t, &l, 0.0, (2.0, 25.0), false, now, false);
        r.pointer_move(Some(&l), 0.0, (82.0, 25.0), now, false);
        assert!(
            r.retain(|id| id != t).is_some(),
            "cleared/reclaimed/hidden tile"
        );
        assert!(r.selection.is_none());
    }

    #[test]
    fn a_press_outside_output_clears_the_selection_and_reading_focus() {
        // A stale OUTPUT selection must not take a later composer Ctrl+C.
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        r.pointer_down(t, &l, 0.0, (2.0, 25.0), false, now, true);
        r.pointer_move(Some(&l), 0.0, (82.0, 25.0), now, true);
        r.pointer_up(Some(&l), 0.0, (82.0, 25.0), now);
        assert!(r.tab(t, &l, 0.0, false, true));
        let cleared = r.press_outside().expect("the selection clears");
        assert!(cleared.resume_tail, "the caller resumes the tail it held");
        assert!(r.selection.is_none() && r.focus.is_none());
        assert_eq!(r.copy(t, &l), None);
        assert_eq!(r.press_outside(), None, "nothing left to clear");
    }

    #[test]
    fn a_focused_link_keeps_focus_while_output_streams_in() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        assert!(r.tab(t, &l, 0.0, false, true));
        // Append: same bytes.
        let mut appended = layout("see docs here\nline two\nline three\n\nls -la\nmore");
        appended.reading.links = l.reading.links.clone();
        appended.reading.code_blocks = l.reading.code_blocks.clone();
        assert_eq!(r.remap(t, &l, &appended), None);
        assert_eq!(r.focus, Some((t, ReadingStop::Link(0))));
        // Head trim: a new link now comes first; focus follows "docs".
        let mut trimmed = layout("x [y] z\nsee docs here\nline two");
        trimmed.reading.links = vec![
            PortalLink {
                start: 3,
                end: 4,
                href: "https://example.com/y".into(),
            },
            PortalLink {
                start: 12,
                end: 16,
                href: "https://example.com/a".into(),
            },
        ]
        .into();
        let mut prior = appended.clone();
        prior.content = "q\nx [y] z\nsee docs here\nline two".into();
        prior.reading.links = vec![
            PortalLink {
                start: 5,
                end: 6,
                href: "https://example.com/y".into(),
            },
            PortalLink {
                start: 14,
                end: 18,
                href: "https://example.com/a".into(),
            },
        ]
        .into();
        r.focus = Some((t, ReadingStop::Link(1)));
        assert_eq!(r.remap(t, &prior, &trimmed), None);
        assert_eq!(r.focus, Some((t, ReadingStop::Link(1))));
        assert_eq!(
            r.activate(t, &trimmed, now),
            Some(ReadingEffect::Open {
                tile: t,
                href: "https://example.com/a".into()
            }),
            "Enter still opens the focused link"
        );
        // Same text, new href: the old target is gone, so focus leaves.
        let mut retargeted = trimmed.clone();
        retargeted.reading.links = vec![
            trimmed.reading.links[0].clone(),
            PortalLink {
                href: "https://example.com/b".into(),
                ..trimmed.reading.links[1].clone()
            },
        ]
        .into();
        r.remap(t, &trimmed, &retargeted);
        assert_eq!(r.focus, None);
    }

    #[test]
    fn hover_is_re_resolved_after_a_reshape() {
        let (mut r, t, l) = (OutputReading::default(), SceneId::new(), doc());
        r.pointer_hover(Some(t), Some(&l), 0.0, LINK);
        assert_eq!(r.hover(t), Some(ReadingTarget::Link(0)));
        // The head trimmed away the link's line: the pointer is over text now.
        let trimmed = layout("line two\nline three");
        r.remap(t, &l, &trimmed);
        r.rehover(t, &trimmed, 0.0);
        assert!(matches!(r.hover(t), Some(ReadingTarget::Text(_))));
        assert_eq!(r.link_hint(t, &trimmed), None);
    }

    #[test]
    fn tab_walks_visible_links_then_copy_buttons_and_enter_activates() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        assert!(
            !r.tab(t, &l, 0.0, false, false),
            "no entry without the composer origin"
        );
        assert!(r.tab(t, &l, 0.0, false, true));
        assert_eq!(r.focus, Some((t, ReadingStop::Link(0))));
        assert_eq!(
            r.activate(t, &l, now),
            Some(ReadingEffect::Open {
                tile: t,
                href: "https://example.com/a".into()
            })
        );
        assert_eq!(r.link_hint(t, &l).as_deref(), Some("example.com"));
        // The pressed link's feedback replaces the host in its hint, sized to
        // the words; another link's or tile's feedback does not.
        let host = r.decor(t, &l, 0.0, None).hint.unwrap();
        let feedback = |tile, href: &str| {
            (
                LinkFeedbackTarget::PortalLink {
                    tile,
                    href: href.into(),
                },
                LinkFeedbackState::Failed,
            )
        };
        let shown = r.decor(t, &l, 0.0, Some(&feedback(t, "https://example.com/a")));
        assert_eq!(shown.hint_feedback, Some(LinkFeedbackState::Failed));
        assert_eq!(shown.hint.as_ref().unwrap().0, "example.com", "admin hint");
        assert!(
            shown.hint.unwrap().1.width > host.1.width,
            "Couldn't open fits"
        );
        for other in [
            feedback(t, "https://example.com/b"),
            feedback(SceneId::new(), "https://example.com/a"),
        ] {
            assert_eq!(r.decor(t, &l, 0.0, Some(&other)).hint_feedback, None);
        }
        assert!(r.tab(t, &l, 0.0, false, false));
        assert_eq!(
            r.activate(t, &l, now),
            Some(ReadingEffect::Copy("ls -la".into()))
        );
        assert!(
            r.decor(t, &l, 0.0, None)
                .copy_button
                .is_some_and(|b| b.copied && b.focused)
        );
        assert!(!r.tab(t, &l, 0.0, false, false), "leaving OUTPUT");
        assert!(r.focus.is_none());
    }

    #[test]
    fn copy_button_shows_on_hover_and_copies_the_block_verbatim() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        r.pointer_hover(Some(t), Some(&l), 0.0, (5.0, 85.0));
        let button = r
            .decor(t, &l, 0.0, None)
            .copy_button
            .expect("hovering the block");
        assert_eq!(button.bounds, Rect::new(320.0, 80.0, 80.0, 20.0));
        let at = (330.0, 85.0);
        assert_eq!(
            reading_cursor(target_at(&l, 0.0, at)),
            PortalCursor::Pointer
        );
        assert_eq!(
            click(&mut r, t, &l, at, now).effect,
            Some(ReadingEffect::Copy("ls -la".into()))
        );
        assert!(r.decor(t, &l, 0.0, None).copy_button.unwrap().copied);
        r.pointer_hover(Some(t), Some(&l), 0.0, (5.0, 5.0));
        assert!(
            r.decor(t, &l, 0.0, None).copy_button.is_none(),
            "Copied ends when the button hides"
        );
    }

    #[test]
    fn cursor_is_ibeam_over_text_hand_over_links_arrow_elsewhere() {
        let l = doc();
        assert_eq!(
            reading_cursor(target_at(&l, 0.0, (5.0, 25.0))),
            PortalCursor::Text
        );
        assert_eq!(
            reading_cursor(target_at(&l, 0.0, LINK)),
            PortalCursor::Pointer
        );
        assert_eq!(
            reading_cursor(target_at(&l, 0.0, (300.0, 25.0))),
            PortalCursor::Default
        );
        assert_eq!(
            reading_cursor(target_at(&l, 0.0, (500.0, 25.0))),
            PortalCursor::Default
        );
    }

    #[test]
    fn hint_shows_the_href_host_under_the_link_only_while_hovered() {
        let (mut r, t, l) = (OutputReading::default(), SceneId::new(), doc());
        r.pointer_hover(Some(t), Some(&l), 0.0, LINK);
        let decor = r.decor(t, &l, 0.0, None);
        assert_eq!(decor.link, Some((4, 8)));
        let (host, rect) = decor.hint.expect("hint");
        assert_eq!(host, "example.com");
        assert_eq!(rect.y, 20.0, "below the link row");
        assert_eq!(r.link_hint(t, &l).as_deref(), Some("example.com"));
        r.pointer_hover(Some(t), Some(&l), 0.0, (5.0, 25.0));
        assert_eq!(r.link_hint(t, &l), None);
    }

    #[test]
    fn edge_scroll_formula_and_injected_clock_stepping() {
        let vp = Rect::new(0.0, 0.0, 400.0, 200.0); // 10 lines at 20 px
        assert_eq!(edge_scroll_lines(vp, 20.0, 0.0), 0);
        assert_eq!(edge_scroll_lines(vp, 20.0, 100.0), 0);
        assert_eq!(edge_scroll_lines(vp, 20.0, 200.0), 0);
        assert_eq!(edge_scroll_lines(vp, 20.0, -10.0), -1, "0.5 lines above");
        assert_eq!(edge_scroll_lines(vp, 20.0, -50.0), -3, "2.5 lines above");
        assert_eq!(
            edge_scroll_lines(vp, 20.0, -1000.0),
            -10,
            "capped at viewport lines"
        );
        assert_eq!(edge_scroll_lines(vp, 20.0, 210.0), 1, "0.5 lines below");
        assert_eq!(edge_scroll_lines(vp, 20.0, 250.0), 3, "2.5 lines below");
        assert_eq!(edge_scroll_lines(vp, 20.0, 9000.0), 10, "capped below too");

        // R8.1 S1-S4 over a 200-line transcript on an injected clock.
        let text: String = (0..200)
            .map(|i| format!("row {i:03} body"))
            .collect::<Vec<_>>()
            .join("\n");
        let l = layout(&text);
        let max_scroll = l.height - l.viewport.height;
        let (mut r, t) = (OutputReading::default(), SceneId::new());
        let mut now = Instant::now();
        let mut scroll_y = max_scroll; // tail: rows 190..199 visible

        // Press in the last visible line (row 199), drag 0.5 lines above top.
        r.pointer_down(t, &l, scroll_y, (40.0, 190.0), false, now, true);
        r.pointer_move(Some(&l), scroll_y, (0.0, -10.0), now, true);
        assert_eq!(r.next_edge_scroll(), Some(now + EDGE_SCROLL_INTERVAL));
        assert_eq!(
            r.due_edge_scroll(&l, scroll_y, now + Duration::from_millis(49)),
            None
        );

        let step =
            |r: &mut OutputReading, l: &PortalDocumentLayout, scroll_y: &mut f32, now: Instant| {
                let Some((_, dy)) = r.due_edge_scroll(l, *scroll_y, now) else {
                    return false;
                };
                let prev = *scroll_y;
                *scroll_y = (*scroll_y + dy).clamp(0.0, l.height - l.viewport.height);
                r.finish_edge_scroll(
                    l,
                    *scroll_y,
                    (*scroll_y - prev).abs() > f32::EPSILON,
                    now,
                    false,
                );
                true
            };
        for _ in 0..10 {
            now += EDGE_SCROLL_INTERVAL;
            assert!(step(&mut r, &l, &mut scroll_y, now));
        }
        assert_eq!(max_scroll - scroll_y, 10.0 * 20.0, "10 lines in 10 steps");
        let after_10 = r.selected_text(t, &l).expect("selected");
        assert!(after_10.starts_with("row 180 body"));
        assert!(after_10.ends_with("row "));

        // Hold 2.5 lines above top for 10 steps -> 30 more lines.
        let before_30 = scroll_y;
        r.pointer_move(Some(&l), scroll_y, (0.0, -50.0), now, false);
        for _ in 0..10 {
            now += EDGE_SCROLL_INTERVAL;
            assert!(step(&mut r, &l, &mut scroll_y, now));
        }
        assert_eq!(
            before_30 - scroll_y,
            30.0 * 20.0,
            "30 lines at 2.5 lines above"
        );

        // R8.1 S3: an append during the drag keeps the selection on the same text.
        let grown = layout(&format!("{text}\nrow 200 appended"));
        let before_append = r.selected_text(t, &l).unwrap();
        assert_eq!(r.remap(t, &l, &grown), None);
        assert_eq!(
            r.selected_text(t, &grown).as_deref(),
            Some(before_append.as_str())
        );

        // R8.1 S2: moving back inside disarms immediately.
        r.pointer_move(Some(&grown), scroll_y, (40.0, 20.0), now, false);
        assert_eq!(r.next_edge_scroll(), None);

        // Drag far above until transcript start -> disarms automatically at 0.
        r.pointer_move(Some(&grown), scroll_y, (0.0, -500.0), now, false);
        assert!(r.next_edge_scroll().is_some());
        for _ in 0..30 {
            if r.next_edge_scroll().is_none() {
                break;
            }
            now += EDGE_SCROLL_INTERVAL;
            step(&mut r, &grown, &mut scroll_y, now);
        }
        assert_eq!(scroll_y, 0.0, "reached transcript start");
        assert_eq!(r.next_edge_scroll(), None, "disarmed at start");

        // R8.1 S4: release outside the HUD keeps the selection and stops scrolling.
        let kept = r.selected_text(t, &grown).unwrap();
        assert!(kept.starts_with("row 000 body"));
        r.pointer_up(Some(&grown), scroll_y, (-50.0, -500.0), now);
        assert_eq!(r.next_edge_scroll(), None);
        assert_eq!(r.selected_text(t, &grown).as_deref(), Some(kept.as_str()));

        // Pressing at byte 0 of the first visible row and dragging straight up
        // leaves selection empty on move, then starts it on the first tick.
        r.escape();
        scroll_y = 200.0; // row 10 at top of viewport
        now += Duration::from_secs(1);
        r.pointer_down(t, &grown, scroll_y, (0.0, 2.0), false, now, false);
        let moved = r.pointer_move(Some(&grown), scroll_y, (0.0, -10.0), now, false);
        assert!(!moved.selection_started && r.selection.is_none());
        now += EDGE_SCROLL_INTERVAL;
        let (_, dy) = r.due_edge_scroll(&grown, scroll_y, now).expect("due");
        scroll_y = (scroll_y + dy).clamp(0.0, grown.height - grown.viewport.height);
        assert!(
            r.finish_edge_scroll(&grown, scroll_y, true, now, false),
            "first edge-scroll tick reports selection_started"
        );
        assert!(r.selection.is_some());
    }

    #[test]
    fn shift_click_extends_backwards_across_scroll_and_never_opens_links() {
        let (mut r, t, l, now) = (
            OutputReading::default(),
            SceneId::new(),
            doc(),
            Instant::now(),
        );
        // R8.2 S5: with no prior press in this OUTPUT, Shift+click acts as a plain click.
        let down = r.pointer_down(t, &l, 0.0, LINK, true, now, true);
        assert!(!down.selection_started);
        assert!(r.pointer_up(Some(&l), 0.0, LINK, now).effect.is_some());
        assert!(r.selection.is_none());

        // R8.2 S1: word selected -> Shift+click below runs from word start to clicked pos.
        let t1 = now + Duration::from_secs(3);
        let word = (25.0, 25.0); // "line" in "line two" (bytes 14..18)
        click(&mut r, t, &l, word, t1);
        r.pointer_down(
            t,
            &l,
            0.0,
            word,
            false,
            t1 + Duration::from_millis(100),
            true,
        );
        r.pointer_up(Some(&l), 0.0, word, t1 + Duration::from_millis(100));
        assert_eq!(r.selected_text(t, &l).as_deref(), Some("line"));
        r.pointer_down(
            t,
            &l,
            0.0,
            (42.0, 45.0),
            true,
            t1 + Duration::from_millis(300),
            true,
        );
        r.pointer_up(Some(&l), 0.0, (42.0, 45.0), t1 + Duration::from_millis(300));
        assert_eq!(r.selected_text(t, &l).as_deref(), Some("line two\nline"));

        // R8.2 S4 + S3: Shift+click before anchor runs backwards (anchor stays) and
        // Shift+click on a link extends without opening it.
        let s3 = r.pointer_down(
            t,
            &l,
            0.0,
            LINK,
            true,
            t1 + Duration::from_millis(400),
            true,
        );
        assert!(s3.handled);
        let up = r.pointer_up(Some(&l), 0.0, LINK, t1 + Duration::from_millis(400));
        assert_eq!(up.effect, None, "Shift+click on link does not open it");
        assert_eq!(r.selected_text(t, &l).as_deref(), Some("cs here\n"));
        assert_eq!(
            r.selection.unwrap().anchor,
            14,
            "anchor stayed at word start"
        );

        // Shift+drag extends continuously from the same anchor.
        let t2 = t1 + Duration::from_secs(1);
        r.pointer_down(t, &l, 0.0, (22.0, 45.0), true, t2, true);
        r.pointer_move(Some(&l), 0.0, (82.0, 45.0), t2, true);
        r.pointer_up(Some(&l), 0.0, (82.0, 45.0), t2);
        assert_eq!(
            r.selected_text(t, &l).as_deref(),
            Some("line two\nline thr")
        );

        // R8.2 S2: plain click at A (no selection), scroll + append/trim, Shift+click at B.
        let tall_text: String = (0..30)
            .map(|i| format!("ln{i:02} content"))
            .collect::<Vec<_>>()
            .join("\n");
        let tall = layout(&tall_text);
        let t3 = t2 + Duration::from_secs(1);
        click(&mut r, t, &tall, (2.0, 25.0), t3); // row 1 ("ln01...") at scroll 0
        assert!(r.selection.is_none());
        // Survives append and head trim (trim row 0 -> row 1 becomes byte 0).
        let appended = layout(&format!("{tall_text}\nln30 more"));
        r.remap(t, &tall, &appended);
        let trimmed = layout(&appended.content[13..]); // drop "ln00 content\n"
        r.remap(t, &appended, &trimmed);
        // Wheel scroll down 200 px, then Shift+click row 12 (visible y = 45 at scroll 200).
        let shift_down = r.pointer_down(
            t,
            &trimmed,
            200.0,
            (42.0, 45.0),
            true,
            t3 + Duration::from_secs(1),
            false,
        );
        assert!(shift_down.selection_started);
        r.pointer_up(
            Some(&trimmed),
            200.0,
            (42.0, 45.0),
            t3 + Duration::from_secs(1),
        );
        let span = r.selected_text(t, &trimmed).unwrap();
        assert!(span.starts_with("ln01 content\n"));
        assert!(span.ends_with("ln13"));
    }

    #[test]
    fn word_and_paragraph_drag_and_select_all() {
        let mut l = layout("one two three four\nsecond line\n\nnext para here\nstill next");
        l.reading.links = vec![PortalLink {
            start: 0,
            end: 3,
            href: "https://example.com/one".into(),
        }]
        .into();
        let (mut r, t, now) = (OutputReading::default(), SceneId::new(), Instant::now());

        // R8.3 S1: double-click "two" (x=55) and drag right onto "four" (x=155) ->
        // three whole words ("two three four"); drag back left onto "one" (x=15) ->
        // whole words to the left keeping "two" ("one two").
        let two = (55.0, 5.0);
        click(&mut r, t, &l, two, now);
        r.pointer_down(
            t,
            &l,
            0.0,
            two,
            false,
            now + Duration::from_millis(100),
            true,
        );
        assert_eq!(r.selected_text(t, &l).as_deref(), Some("two"));
        r.pointer_move(
            Some(&l),
            0.0,
            (155.0, 5.0),
            now + Duration::from_millis(120),
            true,
        );
        assert_eq!(r.selected_text(t, &l).as_deref(), Some("two three four"));
        r.pointer_move(
            Some(&l),
            0.0,
            (15.0, 5.0),
            now + Duration::from_millis(140),
            true,
        );
        assert_eq!(r.selected_text(t, &l).as_deref(), Some("one two"));
        r.pointer_up(Some(&l), 0.0, (15.0, 5.0), now + Duration::from_millis(150));

        // R8.3 S2: triple-click first paragraph and drag into the second -> both whole paragraphs.
        let t2 = now + Duration::from_secs(1);
        click(&mut r, t, &l, two, t2);
        click(&mut r, t, &l, two, t2 + Duration::from_millis(100));
        r.pointer_down(
            t,
            &l,
            0.0,
            two,
            false,
            t2 + Duration::from_millis(200),
            true,
        );
        assert_eq!(
            r.selected_text(t, &l).as_deref(),
            Some("one two three four\nsecond line")
        );
        r.pointer_move(
            Some(&l),
            0.0,
            (35.0, 65.0),
            t2 + Duration::from_millis(220),
            true,
        );
        assert_eq!(r.selected_text(t, &l).as_deref(), Some(l.content.as_ref()));
        r.pointer_up(Some(&l), 0.0, (35.0, 65.0), t2 + Duration::from_millis(240));

        // R8.3 S3: double-click drag starting on a link opens once on first release and selects nothing.
        let t3 = t2 + Duration::from_secs(3);
        let on_link = (15.0, 5.0);
        assert!(click(&mut r, t, &l, on_link, t3).effect.is_some());
        r.pointer_down(
            t,
            &l,
            0.0,
            on_link,
            false,
            t3 + Duration::from_millis(100),
            true,
        );
        r.pointer_move(
            Some(&l),
            0.0,
            (120.0, 5.0),
            t3 + Duration::from_millis(120),
            true,
        );
        assert_eq!(
            r.pointer_up(Some(&l), 0.0, (120.0, 5.0), t3 + Duration::from_millis(130))
                .effect,
            None
        );
        assert!(r.selection.is_none(), "multi-click on link selects nothing");

        // R8.4: select_all covers all retained OUTPUT; empty layout is a no-op; retain clears.
        let empty = layout("");
        assert!(!r.select_all(t, &empty, true));
        assert!(r.selection.is_none());
        assert!(r.select_all(t, &l, true));
        assert_eq!(r.selection_chars(t, &l), l.content.chars().count());
        assert_eq!(
            r.copy(t, &l),
            Some(ReadingEffect::Copy(l.content.to_string()))
        );
        assert!(r.retain(|id| id != t).is_some());
        assert!(r.selection.is_none());
    }

    #[test]
    fn copy_feedback_reverts_after_ttl_and_reports_failure() {
        let mut l = layout("intro\nlet x = 1;\noutro");
        l.reading.code_blocks = vec![(6, 16)].into();
        let t = SceneId::new();
        let mut r = OutputReading::default();
        let btn = l.copy_button_rect(0, 0.0).unwrap();
        let pt = (btn.x + 2.0, btn.y + 2.0);
        let t0 = Instant::now();
        r.pointer_move(Some(&l), 0.0, pt, t0, true);
        r.pointer_down(t, &l, 0.0, pt, false, t0, true);
        assert_eq!(
            r.pointer_up(Some(&l), 0.0, pt, t0).effect,
            Some(ReadingEffect::Copy("let x = 1;".into()))
        );
        assert!(!r.finish_copy(true, t0));
        assert!(r.decor(t, &l, 0.0, None).copy_button.unwrap().copied);
        assert!(r.next_copy_feedback_expiry().is_some());
        assert!(r.expire_copy_feedback(t0 + Duration::from_secs(2)));
        assert!(!r.decor(t, &l, 0.0, None).copy_button.unwrap().copied);
        r.pointer_down(t, &l, 0.0, pt, false, t0, true);
        let _ = r.pointer_up(Some(&l), 0.0, pt, t0);
        assert!(r.finish_copy(false, t0));
        assert!(r.decor(t, &l, 0.0, None).copy_button.unwrap().failed);
    }
}
