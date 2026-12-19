//! The panel's sections, in display order. Each reads live facts into rows
//! and applies edits; see [`super::row::Section`] for the contract.

mod agents;
mod appearance;
mod diagnostics;
mod input;
mod layout;
mod network;
mod system;
mod visibility;

pub(crate) use agents::AgentsSection;
pub(crate) use appearance::{AppearanceSection, TokensSection};
pub(crate) use diagnostics::DiagnosticsSection;
pub(crate) use input::InputSection;
pub(crate) use layout::LayoutSection;
pub(crate) use network::NetworkSection;
pub(crate) use system::SystemSection;
pub(crate) use visibility::VisibilitySection;
#[cfg(any(target_os = "windows", test))]
pub(crate) use visibility::hidden_names;

/// How often an open panel re-reads outside state that is costly to read
/// (Windows Firewall rules, the registry). A change made from the panel
/// re-reads at once; one made elsewhere shows within this.
const RECHECK: std::time::Duration = std::time::Duration::from_secs(30);

fn lock<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn saved_note(has_config: bool) -> &'static str {
    ["No config file; lasts until restart", "Saved to config"][usize::from(has_config)]
}

fn badge(
    text: impl Into<String>,
    tone: tze_hud_compositor::PanelTone,
) -> tze_hud_compositor::PanelBadge {
    tze_hud_compositor::PanelBadge {
        text: text.into(),
        tone,
    }
}

/// Whether `checked` is older than [`RECHECK`]; if so, stamps it now.
fn due(checked: &std::sync::Mutex<Option<std::time::Instant>>) -> bool {
    let mut checked = lock(checked);
    let due = checked.is_none_or(|at| at.elapsed() >= RECHECK);
    if due {
        *checked = Some(std::time::Instant::now());
    }
    due
}
