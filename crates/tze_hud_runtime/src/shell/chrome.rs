//! Chrome state — runtime-owned shell state that agents can never see or address.
//!
//! [`ChromeState`] holds the tab slots and the safe-mode flag.
//! The windowed runtime reads it for the safe-mode overlay and mutates it only
//! from the keyboard shortcut path (`handle_shortcut`) and the safe-mode functions.
//! Chrome elements never appear in scene topology and are not addressable via
//! `SceneId`; the overlay itself is drawn by the compositor's windowed frame.

use tze_hud_scene::types::SceneId;

// ─── Tab entry (chrome-internal) ─────────────────────────────────────────────

/// A tab slot as stored in ChromeState, in the scene's tab order.
#[derive(Clone, Debug)]
pub(crate) struct ChromeTab {
    /// Whether this is the currently active tab.
    pub(crate) active: bool,
}

// ─── ChromeState ─────────────────────────────────────────────────────────────

/// The authoritative runtime-owned shell state.
///
/// Protected by `Arc<RwLock<ChromeState>>`; writers hold the lock only for
/// short-lived updates.
///
/// ## Agent exclusion
/// Chrome state is NEVER exposed through any agent-facing API. Chrome elements
/// do NOT appear in scene topology queries. Chrome elements are NOT addressable
/// via SceneId.
#[derive(Debug, Default)]
pub(crate) struct ChromeState {
    /// Current ordered tab list. These are runtime-managed, not agent-supplied.
    pub(crate) tabs: Vec<ChromeTab>,
    /// Currently active tab index (into `tabs`).
    pub(crate) active_tab_index: usize,
    /// Whether safe mode is currently active.
    pub(crate) safe_mode_active: bool,
}

impl ChromeState {
    /// Create a new ChromeState with default configuration.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Add a tab.
    ///
    /// Control plane only — holds write lock for the duration.
    #[cfg(test)]
    pub(crate) fn add_tab(&mut self) {
        let active = self.tabs.is_empty();
        self.tabs.push(ChromeTab { active });
        if active {
            self.active_tab_index = 0;
        }
    }

    /// Switch to tab by index. Returns `true` if the switch occurred.
    pub(crate) fn switch_to_tab_index(&mut self, idx: usize) -> bool {
        if idx >= self.tabs.len() {
            return false;
        }
        if let Some(current) = self.tabs.get_mut(self.active_tab_index) {
            current.active = false;
        }
        self.active_tab_index = idx;
        self.tabs[idx].active = true;
        true
    }

    /// Switch to the next tab (wraps around).
    pub(crate) fn switch_to_next_tab(&mut self) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let next = (self.active_tab_index + 1) % self.tabs.len();
        self.switch_to_tab_index(next)
    }

    /// Switch to the previous tab (wraps around).
    pub(crate) fn switch_to_prev_tab(&mut self) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let prev = if self.active_tab_index == 0 {
            self.tabs.len() - 1
        } else {
            self.active_tab_index - 1
        };
        self.switch_to_tab_index(prev)
    }

    /// Switch to the last tab.
    pub(crate) fn switch_to_last_tab(&mut self) -> bool {
        if self.tabs.is_empty() {
            return false;
        }
        let last = self.tabs.len() - 1;
        self.switch_to_tab_index(last)
    }
}

// ─── Keyboard shortcut handling ───────────────────────────────────────────────

/// Keyboard events that the chrome layer intercepts.
///
/// These are handled before tile hit-testing and are NEVER routed to agents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChromeShortcut {
    /// Ctrl+Tab — switch to the next tab.
    Next,
    /// Ctrl+Shift+Tab — switch to the previous tab.
    Prev,
    /// Ctrl+1 through Ctrl+8 — switch to a specific tab (1-indexed).
    Goto(usize),
    /// Ctrl+9 — switch to the last tab.
    Last,
}

/// Result of processing a keyboard event.
#[derive(Clone, Debug)]
pub(crate) struct ShortcutResult {
    /// Whether the shortcut was consumed (never route to agents if true).
    pub(crate) consumed: bool,
    /// Index of the new active tab, if a tab switch occurred.
    pub(crate) new_tab_index: Option<usize>,
}

/// Handle a [`ChromeShortcut`] against the given [`ChromeState`].
///
/// The state write lock must be held by the caller.
/// Shortcut events are NEVER routed to any agent.
pub(crate) fn handle_shortcut(state: &mut ChromeState, shortcut: ChromeShortcut) -> ShortcutResult {
    let switched = match shortcut {
        ChromeShortcut::Next => state.switch_to_next_tab(),
        ChromeShortcut::Prev => state.switch_to_prev_tab(),
        // n is 1-indexed (Ctrl+1 = index 0, Ctrl+8 = index 7).
        ChromeShortcut::Goto(n) => state.switch_to_tab_index(n.saturating_sub(1)),
        ChromeShortcut::Last => state.switch_to_last_tab(),
    };
    ShortcutResult {
        consumed: true,
        new_tab_index: switched.then_some(state.active_tab_index),
    }
}

// ─── Dismiss tile override ────────────────────────────────────────────────────

/// Result of a dismiss tile action.
///
/// Dismiss is unconditional: local execution, frame-bounded, no agent veto.
/// Works even if the agent is disconnected or in the reconnect grace period.
#[derive(Clone, Debug)]
pub(crate) struct DismissTileResult {
    /// The terminal lease transition. `Some` when the tile's lease was
    /// reclaimed. `None` when the tile or lease was already gone.
    pub(crate) expiry: Option<tze_hud_scene::types::LeaseExpiry>,
}

/// Viewer dismiss of a tile (hover close button): reclaim its lease now.
///
/// The single entry for the human override on a tile. It runs on the input
/// thread's own scene lock, so the tile is gone before the next frame and no
/// agent round trip is involved. The caller publishes `expiry` after releasing
/// the lock. Portal tiles go through
/// `PortalDriver::viewer_dismiss_tile`, which also drops the
/// projection.
pub(crate) fn dismiss_tile(
    scene: &mut tze_hud_scene::graph::SceneGraph,
    tile_id: SceneId,
) -> DismissTileResult {
    DismissTileResult {
        expiry: scene.viewer_dismiss_tile(tile_id),
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;

    fn tabs(count: usize) -> ChromeState {
        let mut state = ChromeState::new();
        for _ in 0..count {
            state.add_tab();
        }
        state
    }

    fn active(state: &ChromeState) -> Vec<bool> {
        state.tabs.iter().map(|tab| tab.active).collect()
    }

    #[test]
    fn tab_switching_wraps_and_keeps_one_active_tab() {
        let mut state = tabs(3);
        assert_eq!(
            active(&state),
            [true, false, false],
            "first tab starts active"
        );
        assert!(state.switch_to_prev_tab());
        assert_eq!(
            (state.active_tab_index, active(&state)),
            (2, vec![false, false, true])
        );
        assert!(state.switch_to_next_tab());
        assert_eq!(
            (state.active_tab_index, active(&state)),
            (0, vec![true, false, false])
        );
        assert!(state.switch_to_last_tab());
        assert_eq!(state.active_tab_index, 2);
        assert!(!state.switch_to_tab_index(5), "out of bounds");
        assert_eq!(state.active_tab_index, 2);

        let mut empty = ChromeState::new();
        assert!(!empty.switch_to_next_tab());
        assert!(!empty.switch_to_prev_tab());
        assert!(!empty.switch_to_last_tab());
    }

    /// Shortcuts are always consumed: they never reach agents.
    #[test]
    fn shortcuts_are_consumed_and_report_the_new_tab() {
        for (start, shortcut, expected) in [
            (0, ChromeShortcut::Next, 1),
            (1, ChromeShortcut::Prev, 0),
            (2, ChromeShortcut::Goto(1), 0),
            (0, ChromeShortcut::Last, 4),
        ] {
            let mut state = tabs(5);
            state.switch_to_tab_index(start);
            let result = handle_shortcut(&mut state, shortcut);
            assert!(result.consumed, "{shortcut:?}");
            assert_eq!(result.new_tab_index, Some(expected), "{shortcut:?}");
            assert_eq!(state.active_tab_index, expected, "{shortcut:?}");
        }
        let result = handle_shortcut(&mut ChromeState::new(), ChromeShortcut::Next);
        assert!(result.consumed && result.new_tab_index.is_none());
    }
}
