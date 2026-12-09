//! Network: the MCP and gRPC ports (saved now, applied by a restart) and
//! Remote agents, whether the HUD listens on the tailnet (applied now; the
//! elevated helper runs only when Windows Firewall would block it).

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use tze_hud_compositor::{PanelBadge, PanelTone};
use tze_hud_config::RuntimeUpdate;

use super::super::row::{BoxFuture, Control, Edit, Row, Section};
use super::super::runtime::{Ports, RuntimeControl};
use crate::firewall::TailnetInbound;
use crate::firewall::remote::RemoteAction;
use crate::launch::Source;

pub(crate) struct NetworkSection {
    control: RuntimeControl,
    /// The last firewall verdict (`None` until the first check finishes).
    verdict: Arc<Mutex<Option<TailnetInbound>>>,
    probing: Arc<AtomicBool>,
    /// When the firewall was last read for the panel.
    checked: Mutex<Option<std::time::Instant>>,
    /// The helper's reason after a failed Allow, until the next firewall read.
    failed: Arc<Mutex<Option<String>>>,
    /// The helper is running: Windows is asking for administrator approval.
    waiting: AtomicBool,
    /// Why the last switch was not saved (it applies until the HUD restarts).
    unsaved: Mutex<Option<String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Remote agents' detail: the setting in effect, then what the firewall
/// does with it.
fn remote_detail(
    on: bool,
    waiting: bool,
    verdict: Option<&TailnetInbound>,
    failed: Option<&str>,
) -> String {
    let can = "Tailnet agents can connect";
    match verdict {
        _ if !on => "Only agents on this PC can connect".to_owned(),
        _ if waiting => "Waiting for administrator approval…".to_owned(),
        None => "Checking Windows Firewall…".to_owned(),
        Some(TailnetInbound::NotApplicable) => "On · Tailscale isn't up".to_owned(),
        Some(TailnetInbound::Allowed { rule: None }) => {
            format!("{can} · Windows Firewall doesn't filter them")
        }
        Some(TailnetInbound::Allowed { rule: Some(r) }) if r == crate::firewall::remote::NAME => {
            can.to_owned()
        }
        Some(TailnetInbound::Allowed { rule: Some(r) }) => format!("{can} · allowed by {r}"),
        Some(TailnetInbound::Blocked { .. }) => failed.into_iter().fold(
            "Windows Firewall blocks tailnet agents".to_owned(),
            |blocked, why| format!("{blocked} · {why}"),
        ),
        Some(TailnetInbound::Unknown { error }) => format!("Firewall state unknown: {error}"),
    }
}

impl NetworkSection {
    pub(crate) const MCP_PORT: &'static str = "network.mcp_port";
    pub(crate) const GRPC_PORT: &'static str = "network.grpc_port";
    pub(crate) const REMOTE: &'static str = "network.remote";
    pub(crate) const REMOTE_ALLOW: &'static str = "network.remote_allow";

    pub(crate) fn new(control: RuntimeControl) -> Self {
        Self {
            control,
            verdict: Arc::default(),
            probing: Arc::default(),
            checked: Mutex::default(),
            failed: Arc::default(),
            waiting: AtomicBool::default(),
            unsaved: Mutex::default(),
        }
    }

    fn port_row(&self, id: &str, label: &str, saved: u16, running: u16, source: Source) -> Row {
        let keywords: &'static [&'static str] = &["port", "listen", "address", "restart"];
        if source.is_pinned() || self.control.config_path.is_none() {
            let why = if source.is_pinned() {
                source.describe()
            } else {
                "No config file to save to".to_owned()
            };
            return Row::new(
                id,
                label,
                Control::ReadOnly {
                    text: running.to_string(),
                    mono: true,
                },
            )
            .detail(why)
            .keywords(keywords);
        }
        let pending = saved != running;
        let detail = match (pending, id == Self::MCP_PORT) {
            (true, true) => format!(
                "Saved to config · running {running} · paired agents must switch after the restart"
            ),
            (true, false) => format!("Saved to config · running {running}"),
            (false, _) => source.describe(),
        };
        // Every paired agent saved the MCP endpoint; changing it strands
        // them until each re-pairs or is told the new port.
        let confirm = (id == Self::MCP_PORT).then(|| {
            "Change the MCP port? Every paired agent must switch to the new port after the \
             restart."
                .to_owned()
        });
        Row::new(
            id,
            label,
            Control::Field {
                text: saved.to_string(),
                confirm,
            },
        )
        .detail(detail)
        .keywords(keywords)
        .badge(pending.then(|| PanelBadge {
            text: "Restart to apply".into(),
            tone: PanelTone::Caution,
        }))
    }

    fn remote_rows(&self) -> Vec<Row> {
        let on = self.control.live.remote_agents.is_on();
        let verdict = lock(&self.verdict).clone();
        let waiting = self.waiting.load(Ordering::Acquire);
        let blocked = on && !waiting && verdict.as_ref().is_some_and(TailnetInbound::is_blocked);
        let mut detail =
            remote_detail(on, waiting, verdict.as_ref(), lock(&self.failed).as_deref());
        if let Some(why) = lock(&self.unsaved).as_deref() {
            detail = format!("{detail} · not saved: {why}; applies until the HUD restarts");
        }
        let keywords: &'static [&'static str] =
            &["firewall", "tailnet", "tailscale", "remote", "allow-remote"];
        let confirm = "Let agents on your tailnet connect? Windows may ask for administrator \
                       approval."
            .to_owned();
        let switch = Row::new(
            Self::REMOTE,
            "Remote agents",
            Control::Grant { on, confirm },
        )
        .detail(detail)
        .keywords(keywords);
        if !blocked {
            return vec![switch];
        }
        let allow = Control::Action { confirm: None };
        vec![
            switch.status(PanelTone::Caution),
            Row::new(Self::REMOTE_ALLOW, "Allow through Windows Firewall", allow)
                .detail("Windows asks for administrator approval")
                .keywords(keywords),
        ]
    }

    /// Read the firewall in the background unless the panel read it within
    /// [`super::RECHECK`] or a fresh answer is cached.
    fn check_firewall(&self) {
        let Some(probe) = self.control.firewall.clone() else {
            return;
        };
        if !self.control.live.remote_agents.is_on() || !super::due(&self.checked) {
            return;
        }
        if let Some(verdict) = probe.cached() {
            (*lock(&self.verdict), *lock(&self.failed)) = (Some(verdict), None);
            return;
        }
        if self.probing.swap(true, Ordering::AcqRel) {
            return;
        }
        let (verdict, probing) = (Arc::clone(&self.verdict), Arc::clone(&self.probing));
        let failed = Arc::clone(&self.failed);
        tokio::task::spawn_blocking(move || {
            probe.current();
            // `None` when a switch forgot the read meanwhile.
            if let Some(found) = probe.last() {
                (*lock(&verdict), *lock(&failed)) = (Some(found), None);
            }
            probing.store(false, Ordering::Release);
        });
    }

    fn set_port(&self, row: &str, text: &str) -> Result<(), String> {
        let port: u16 = text
            .trim()
            .parse()
            .map_err(|_| "Type a port from 0 to 65535 (0 turns it off)".to_owned())?;
        let mut ports = self.control.saved();
        let update = if row == Self::MCP_PORT {
            ports.mcp = port;
            RuntimeUpdate::McpPort(Some(port))
        } else {
            ports.grpc = port;
            RuntimeUpdate::GrpcPort(Some(port))
        };
        if port != 0 && ports.mcp == ports.grpc {
            return Err("MCP and gRPC need different ports".to_owned());
        }
        let is_mcp = row == Self::MCP_PORT;
        self.control.save(update, |s| {
            if is_mcp {
                &mut s.mcp_port
            } else {
                &mut s.grpc_port
            }
        })?;
        *self.control.saved.lock().unwrap_or_else(|e| e.into_inner()) = ports;
        Ok(())
    }

    /// Apply at once, then save (`remote_agents` is written only when off).
    /// On reads the firewall and runs the helper's Allow only when it blocks.
    async fn set_remote(&self, on: bool) -> Result<(), String> {
        self.control.live.remote_agents.set(on);
        let saved = (self.control.write)(&[RuntimeUpdate::RemoteAgents((!on).then_some(false))]);
        *lock(&self.unsaved) = saved.err();
        tracing::info!(on, "control panel: Remote agents switched");
        self.forget();
        let Some(probe) = self.control.firewall.clone().filter(|_| on) else {
            return Ok(());
        };
        let found = tokio::task::spawn_blocking(move || probe.current())
            .await
            .map_err(|e| e.to_string())?;
        let blocked = found.is_blocked();
        // This was the firewall read: a failed Allow's reason stays until the next.
        (*lock(&self.verdict), *lock(&self.checked)) =
            (Some(found), Some(std::time::Instant::now()));
        if blocked {
            self.allow().await;
        }
        Ok(())
    }

    fn forget(&self) {
        if let Some(probe) = &self.control.firewall {
            probe.forget();
        }
        (*lock(&self.verdict), *lock(&self.failed)) = (None, None);
        *lock(&self.checked) = None;
    }

    /// Run the helper's Allow once (one UAC prompt). A failure keeps
    /// listening on and shows its reason; nothing retries by itself.
    async fn allow(&self) {
        self.waiting.store(true, Ordering::Release);
        let Ports { mcp, grpc } = self.control.running;
        let remote = Arc::clone(&self.control.remote);
        let result = tokio::task::spawn_blocking(move || remote(RemoteAction::Allow, [mcp, grpc]))
            .await
            .unwrap_or_else(|e| Err(e.to_string()));
        match result {
            Ok(outcome) => {
                tracing::info!(%outcome, "control panel: firewall lets tailnet agents in");
                self.forget();
                self.check_firewall();
            }
            Err(why) => {
                tracing::warn!(%why, "control panel: firewall helper failed");
                *lock(&self.failed) = why.lines().next().map(str::to_owned);
            }
        }
        self.waiting.store(false, Ordering::Release);
    }
}

impl Section for NetworkSection {
    fn id(&self) -> &'static str {
        "network"
    }

    fn title(&self) -> &'static str {
        "Network"
    }

    fn rows(&self) -> BoxFuture<'_, Vec<Row>> {
        Box::pin(async move {
            let (saved, running, sources) = (
                self.control.saved(),
                self.control.running,
                self.control.sources(),
            );
            let mut rows = vec![
                self.port_row(
                    Self::MCP_PORT,
                    "MCP port",
                    saved.mcp,
                    running.mcp,
                    sources.mcp_port,
                ),
                self.port_row(
                    Self::GRPC_PORT,
                    "gRPC port",
                    saved.grpc,
                    running.grpc,
                    sources.grpc_port,
                ),
            ];
            if self.control.firewall.is_some() {
                rows.extend(self.remote_rows());
            }
            rows
        })
    }

    fn apply<'a>(&'a self, row: &'a str, edit: Edit) -> BoxFuture<'a, Result<(), String>> {
        Box::pin(async move {
            match (row, edit) {
                (Self::MCP_PORT | Self::GRPC_PORT, Edit::Text(text)) => self.set_port(row, &text),
                // Enter without typing: nothing to save.
                (Self::MCP_PORT | Self::GRPC_PORT, Edit::Activate) => Ok(()),
                (Self::REMOTE, Edit::Set(on)) => self.set_remote(on).await,
                (Self::REMOTE_ALLOW, Edit::Activate) => {
                    self.allow().await;
                    Ok(())
                }
                (_, edit) => Err(format!("{row} does not support {edit:?}")),
            }
        })
    }

    fn opened(&self) {
        *self.checked.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn refresh(&self) -> BoxFuture<'_, ()> {
        Box::pin(async move { self.check_firewall() })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::firewall::FirewallProbe;
    use crate::shell::control_panel::runtime::tests::fake;

    fn row<'a>(rows: &'a [Row], id: &str) -> &'a Row {
        rows.iter().find(|r| r.id == id).unwrap()
    }

    /// Remote agents shows the setting in effect in every state, saves
    /// `remote_agents` only when off, never runs the helper for off, and runs
    /// Allow once only when on meets a blocking firewall; a failed Allow or
    /// save keeps the switch applied and says why.
    #[tokio::test]
    async fn remote_agents_switches_listening_and_allows_only_when_blocked() {
        use TailnetInbound::*;
        let blocked = Blocked {
            reason: crate::firewall::BlockReason::NoAllowRule,
            rule: None,
        };
        let allowed = |rule: Option<&str>| Allowed {
            rule: rule.map(Into::into),
        };
        let can = "Tailnet agents can connect";
        for (on, waiting, verdict, failed, want) in [
            (
                false,
                false,
                Some(blocked.clone()),
                None,
                "Only agents on this PC can connect",
            ),
            (
                true,
                true,
                Some(blocked.clone()),
                None,
                "Waiting for administrator approval…",
            ),
            (true, false, None, None, "Checking Windows Firewall…"),
            (
                true,
                false,
                Some(allowed(Some("tze_hud (tailnet)"))),
                None,
                can,
            ),
            (
                true,
                false,
                Some(allowed(Some("Tailscale-In"))),
                None,
                &format!("{can} · allowed by Tailscale-In"),
            ),
            (
                true,
                false,
                Some(allowed(None)),
                None,
                &format!("{can} · Windows Firewall doesn't filter them"),
            ),
            (
                true,
                false,
                Some(blocked.clone()),
                Some("declined"),
                "Windows Firewall blocks tailnet agents · declined",
            ),
            (
                true,
                false,
                Some(Unknown { error: "e".into() }),
                None,
                "Firewall state unknown: e",
            ),
            (
                true,
                false,
                Some(NotApplicable),
                None,
                "On · Tailscale isn't up",
            ),
        ] {
            assert_eq!(remote_detail(on, waiting, verdict.as_ref(), failed), want);
        }

        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("c.toml");
        // The saved key, read back as the next start reads it.
        let saved = || {
            tze_hud_config::runtime_section(&std::fs::read_to_string(&config).unwrap())?
                .remote_agents
        };
        let effects = Arc::new(Mutex::new(Vec::new()));
        let verdict = Arc::new(Mutex::new(blocked.clone()));
        let read = Arc::clone(&verdict);
        let probe = Arc::new(FirewallProbe::new(move || read.lock().unwrap().clone()));
        let mut control = fake(&config, Arc::clone(&effects), Some(probe));
        let section = NetworkSection::new(control.clone());
        let set = async |section: &NetworkSection, on| {
            section.apply(NetworkSection::REMOTE, Edit::Set(on)).await
        };
        let rows = async |section: &NetworkSection| -> Vec<Row> {
            let rows = section.rows().await.into_iter();
            rows.filter(|r| r.id.starts_with(NetworkSection::REMOTE))
                .collect()
        };
        set(&section, false).await.unwrap();
        assert!(!control.live.remote_agents.is_on() && saved() == Some(false));
        let off = rows(&section).await;
        assert_eq!(off.len(), 1);
        assert!(
            matches!(&off[0].control, Control::Grant { on: false, confirm } if confirm.starts_with("Let agents on your tailnet connect?"))
        );
        assert!(effects.lock().unwrap().is_empty(), "off runs no helper");
        set(&section, true).await.unwrap();
        assert_eq!(*effects.lock().unwrap(), ["Allow [9090, 50051]"]);
        assert!(control.live.remote_agents.is_on() && saved().is_none());
        for other in [allowed(None), Unknown { error: "e".into() }, NotApplicable] {
            *verdict.lock().unwrap() = other;
            set(&section, false).await.unwrap();
            set(&section, true).await.unwrap();
        }
        assert_eq!(effects.lock().unwrap().len(), 1, "only blocked runs Allow");

        *verdict.lock().unwrap() = blocked;
        control.remote = Arc::new(|_, _| Err("UAC declined\ndetails".into()));
        control.write = Arc::new(|_| Err("read-only".into()));
        let section = NetworkSection::new(control.clone());
        set(&section, false).await.unwrap();
        set(&section, true).await.unwrap();
        section.refresh().await;
        let failed = rows(&section).await;
        assert!(
            control.live.remote_agents.is_on(),
            "applies for the session"
        );
        assert_eq!(
            failed[0].detail.as_deref(),
            Some(
                "Windows Firewall blocks tailnet agents · UAC declined · not saved: read-only; applies until the HUD restarts"
            )
        );
        assert_eq!(failed[1].id, NetworkSection::REMOTE_ALLOW);
    }

    /// A port is saved typed, refused when it is not a port or equals the
    /// other one, and a pinned port is read-only naming its flag.
    #[tokio::test]
    async fn ports_save_validate_and_respect_pins() {
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("c.toml");
        let control = fake(&config, Arc::default(), None);
        control.sources.lock().unwrap().mcp_port = Source::Flag("--mcp-port");
        let section = NetworkSection::new(control.clone());

        let rows = section.rows().await;
        let mcp = row(&rows, NetworkSection::MCP_PORT);
        assert!(matches!(mcp.control, Control::ReadOnly { .. }));
        assert_eq!(mcp.detail.as_deref(), Some("Set by --mcp-port"));
        assert_eq!(row(&rows, NetworkSection::GRPC_PORT).badge, None);

        for (text, why) in [("x", "Type a port"), ("9090", "different ports")] {
            let err = section
                .apply(NetworkSection::GRPC_PORT, Edit::Text(text.into()))
                .await
                .unwrap_err();
            assert!(err.contains(why), "{text}: {err}");
        }
        section
            .apply(NetworkSection::GRPC_PORT, Edit::Text(" 50061 ".into()))
            .await
            .unwrap();
        assert!(
            std::fs::read_to_string(&config)
                .unwrap()
                .contains("grpc_port = 50061")
        );
        assert_eq!(control.pending(), ["gRPC port"]);
        let rows = section.rows().await;
        let grpc = row(&rows, NetworkSection::GRPC_PORT);
        assert_eq!(
            grpc.control,
            Control::Field {
                text: "50061".into(),
                confirm: None,
            }
        );
        assert_eq!(
            grpc.detail.as_deref(),
            Some("Saved to config · running 50051")
        );
        assert_eq!(grpc.badge.as_ref().unwrap().text, "Restart to apply");

        // Back to the running port: nothing pending.
        section
            .apply(NetworkSection::GRPC_PORT, Edit::Text("50051".into()))
            .await
            .unwrap();
        assert!(control.pending().is_empty());
        assert_eq!(
            row(&section.rows().await, NetworkSection::GRPC_PORT)
                .detail
                .as_deref(),
            Some("Saved to config")
        );
    }
}
