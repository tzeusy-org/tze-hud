//! Network/runtime-context bootstrap helpers for the windowed runtime.

use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use tokio::sync::Mutex;
use tze_hud_protocol::proto::session::hud_session_server::HudSessionServer;
use tze_hud_protocol::session::SharedState;
use tze_hud_protocol::session_server::{HudSessionImpl, SessionDeps};
use tze_hud_scene::config::SharedAgents;

use super::WindowedConfig;
use crate::net_addrs::{Cut, RemoteAgents, cut_off, listen_addrs, listen_ips, serve_tailnet};
use crate::runtime_context::{RuntimeContext, SharedRuntimeContext};
use crate::threads::NetworkRuntime;

/// Build a `RuntimeContext` from the windowed config (see
/// [`RuntimeContext::from_toml`]).
pub(super) fn build_runtime_context(cfg: &WindowedConfig) -> SharedRuntimeContext {
    Arc::new(RuntimeContext::from_toml(cfg.config_toml.as_deref()))
}

/// Start network services (gRPC) on a dedicated Tokio multi-thread runtime.
///
/// Returns `(network_rt, handles,..., grpc_bound_addrs)`:
/// - `network_rt` is `Some(NetworkRuntime)` when `grpc_port != 0`; `None` if
///   all services are disabled (port 0 disables gRPC).
/// - `handles` contains join handles for each spawned server task.
/// - `grpc_bound_addrs` are the *actually bound* socket addresses when gRPC is
///   enabled and bound successfully; empty when gRPC is disabled.
///
/// ## gRPC server
///
/// When `grpc_port != 0`, starts the `HudSession` gRPC server on
/// `127.0.0.1:grpc_port` plus every local Tailscale address (see
/// [`crate::net_addrs`]); nothing else. A Tailscale address that appears after
/// startup gets a listener too.
/// Setting `grpc_port = 0` skips server creation (compositor-only mode).
///
/// The listeners are bound *eagerly* (before the serve task is spawned) so a
/// port conflict fails startup fast and the returned `grpc_bound_addrs` reflect
/// listeners that are genuinely up — rather than an address the serve task
/// might fail to bind asynchronously.
///
/// ## Errors
///
/// Returns `Err` if the `NetworkRuntime` Tokio runtime cannot be created, if
/// or if the loopback gRPC listener fails to bind (e.g. the port is already in
/// use).
type NetworkServices = (
    Option<NetworkRuntime>,
    Vec<tokio::task::JoinHandle<()>>,
    Option<tze_hud_protocol::session_server::DegradationNoticeSender>,
    Vec<std::net::SocketAddr>,
);

#[allow(clippy::type_complexity)] // return type is self-documenting in this internal helper
#[cfg(test)]
pub(super) fn start_network_services(
    grpc_port: u16,
    agents: SharedAgents,
    shared_state: Arc<Mutex<SharedState>>,
    runtime_context: SharedRuntimeContext,
) -> Result<NetworkServices, Box<dyn std::error::Error>> {
    start_network_services_with_render_wake(
        grpc_port,
        agents,
        shared_state,
        runtime_context,
        Default::default(),
        tze_hud_scene::render_wake::RenderWakeNotifier::default(),
        None,
        Arc::default(),
        Default::default(),
    )
}

#[allow(clippy::type_complexity, clippy::too_many_arguments)]
pub(super) fn start_network_services_with_render_wake(
    grpc_port: u16,
    agents: SharedAgents,
    shared_state: Arc<Mutex<SharedState>>,
    runtime_context: SharedRuntimeContext,
    publication_defaults: tze_hud_scene::PublicationDefaults,
    render_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    bind_gate: Option<crate::operator::handoff::BindGate>,
    grpc_binds: Arc<std::sync::Mutex<Vec<std::net::SocketAddr>>>,
    remote: RemoteAgents,
) -> Result<NetworkServices, Box<dyn std::error::Error>> {
    if grpc_port == 0 {
        tracing::info!(
            "windowed runtime: gRPC server disabled (grpc_port = 0); running compositor-only"
        );
        // Compositor-only mode has no resident sessions or notice sender.
        // Local input-response correlation still drains in the compositor.
        return Ok((None, Vec::new(), None, Vec::new()));
    }

    start_enabled_network_services(
        grpc_port,
        agents,
        shared_state,
        runtime_context,
        publication_defaults,
        render_wake,
        bind_gate,
        grpc_binds,
        remote,
        #[cfg(test)]
        None,
        #[cfg(test)]
        None,
    )
}

/// Exercise enabled startup with a listener that stays owned from allocation
/// through adoption by the real server. Production port zero stays disabled.
#[cfg(test)]
fn start_network_services_on_listener(
    listener: std::net::TcpListener,
    agents: SharedAgents,
    shared_state: Arc<Mutex<SharedState>>,
    runtime_context: SharedRuntimeContext,
    publication_defaults: tze_hud_scene::PublicationDefaults,
    tailnet_fixture: Option<crate::net_addrs::TailnetFixture>,
) -> Result<NetworkServices, Box<dyn std::error::Error>> {
    let grpc_port = listener.local_addr()?.port();
    listener.set_nonblocking(true)?;
    start_enabled_network_services(
        grpc_port,
        agents,
        shared_state,
        runtime_context,
        publication_defaults,
        tze_hud_scene::render_wake::RenderWakeNotifier::default(),
        None,
        Arc::default(),
        Default::default(),
        Some(listener),
        tailnet_fixture,
    )
}

#[allow(clippy::type_complexity)]
#[allow(clippy::too_many_arguments)] // Shared runtime dependencies and test-only address injection.
fn start_enabled_network_services(
    grpc_port: u16,
    agents: SharedAgents,
    shared_state: Arc<Mutex<SharedState>>,
    runtime_context: SharedRuntimeContext,
    publication_defaults: tze_hud_scene::PublicationDefaults,
    render_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    bind_gate: Option<crate::operator::handoff::BindGate>,
    grpc_binds: Arc<std::sync::Mutex<Vec<std::net::SocketAddr>>>,
    remote: RemoteAgents,
    #[cfg(test)] fixture_listener: Option<std::net::TcpListener>,
    #[cfg(test)] tailnet_fixture: Option<crate::net_addrs::TailnetFixture>,
) -> Result<NetworkServices, Box<dyn std::error::Error>> {
    // Build the multi-thread Tokio runtime for network tasks.
    let network_rt = NetworkRuntime::new()
        .map_err(|e| format!("windowed runtime: failed to build network Tokio runtime: {e}"))?;

    // Loopback plus the local Tailscale addresses, nothing else.
    #[cfg(not(test))]
    let initial_ips = listen_ips(&remote);
    #[cfg(test)]
    let initial_ips = tailnet_fixture
        .as_ref()
        .map_or_else(|| listen_ips(&remote), |f| f.initial_ips.clone());
    let addrs = listen_addrs(&initial_ips, grpc_port);

    let service = HudSessionImpl::from_deps(SessionDeps {
        publication_defaults,
        resource_budget: runtime_context.resource_budget(),
        budget_enforcer: Some(std::sync::Arc::new(
            crate::mutation_budget_bridge::RuntimeMutationBudgetEnforcer::with_limits(
                runtime_context.operational_envelope.max_resident_sessions,
            ),
        )),
        render_wake,
        ..SessionDeps::new(shared_state, agents)
    });

    let degradation_notices = service.degradation_notices.clone();

    // Bind the listeners eagerly. `std::net::TcpListener::bind` is
    // synchronous and needs no reactor, so a port conflict fails startup fast
    // and the returned addresses belong to listeners that are genuinely up.
    // Loopback must bind; a Tailscale address that fails to bind is skipped.
    let mut std_listeners = Vec::with_capacity(addrs.len());
    #[cfg(test)]
    if let Some(listener) = fixture_listener {
        std_listeners.push(listener);
    }
    // A handed-over instance binds later, once the old one has let go (the
    // spawned task below waits on the gate). Report no binds until then.
    if bind_gate.is_none() {
        for (i, addr) in addrs.iter().enumerate() {
            #[cfg(test)]
            if i == 0 && !std_listeners.is_empty() {
                // The fixture already owns this loopback listener. All other
                // binding and serving still uses the production path below.
                continue;
            }
            match bind_nonblocking(*addr) {
                Ok(l) => std_listeners.push(l),
                Err(e) if i == 0 => {
                    return Err(format!(
                        "windowed runtime: failed to bind gRPC listener on {addr}: {e}"
                    )
                    .into());
                }
                Err(e) => {
                    tracing::warn!(addr = %addr, error = %e, "gRPC: failed to bind Tailscale address")
                }
            }
        }
    }
    let grpc_bound_addrs = std_listeners
        .iter()
        .map(std::net::TcpListener::local_addr)
        .collect::<std::io::Result<Vec<_>>>()
        .map_err(|e| format!("windowed runtime: failed to read gRPC local_addr: {e}"))?;

    // One accept task per listener feeds a single stream into the server, so
    // listeners can be added later (a Tailscale address that appears after
    // startup) without restarting it.
    let (conn_tx, conn_rx) = tokio::sync::mpsc::channel::<std::io::Result<CutStream>>(64);
    let handle = network_rt.rt.spawn(async move {
        if let Some(gate) = bind_gate {
            match bind_after_handoff(&gate, &addrs).await {
                Some(listeners) => std_listeners = listeners,
                None => return,
            }
        }
        // Tailnet listeners (all but loopback) end with Remote agents' session.
        let (session, mut tailnet) = (tokio::sync::watch::channel(()).0, Vec::new());
        for (i, l) in std_listeners.into_iter().enumerate() {
            // `from_std` requires a Tokio reactor, so it runs inside the task.
            match tokio::net::TcpListener::from_std(l) {
                Ok(l) => {
                    let local = l.local_addr().expect("bound listener has an address");
                    grpc_binds.lock().unwrap_or_else(|e| e.into_inner()).push(local);
                    let cut = (i > 0).then(|| session.subscribe());
                    tailnet.extend(cut.as_ref().map(|_| local));
                    tokio::spawn(accept_into(l, conn_tx.clone(), cut));
                }
                Err(e) => tracing::error!(error = %e, "gRPC: failed to adopt bound listener into Tokio runtime"),
            }
        }
        #[cfg(test)]
        let injected = tailnet_fixture.as_ref().map(|fixture| fixture.bind.clone());
        let (seed, off) = (Arc::clone(&grpc_binds), Arc::clone(&grpc_binds));
        let watcher = tokio::spawn(serve_tailnet(remote, (session, tailnet),
            move || seed.lock().unwrap_or_else(|e| e.into_inner()).iter().map(|a| a.ip()).collect(),
            move |ip, cut| {
            let addr = std::net::SocketAddr::new(ip, grpc_port);
            match crate::net_addrs::bind_listener(
                addr,
                #[cfg(test)]
                injected.as_ref(),
            ).and_then(tokio::net::TcpListener::from_std) {
                Ok(l) => {
                    let local = l.local_addr().expect("bound listener has an address");
                    tracing::info!(addr = %local, "gRPC listener bound (address change/retry)");
                    grpc_binds.lock().unwrap_or_else(|e| e.into_inner()).push(local);
                    tokio::spawn(accept_into(l, conn_tx.clone(), Some(cut.clone())));
                    Some(local)
                }
                Err(e) => {
                    tracing::warn!(addr = %addr, error = %e, "gRPC: failed to bind Tailscale address");
                    None
                }
            }
        },
        move |cut| off.lock().unwrap_or_else(|e| e.into_inner()).retain(|a| !cut.contains(a)),
        #[cfg(test)]
        tailnet_fixture,
        ));
        tonic::transport::Server::builder()
            .add_service(HudSessionServer::new(service))
            .serve_with_incoming(tokio_stream::wrappers::ReceiverStream::new(conn_rx))
            .await
            .unwrap_or_else(|e| {
                tracing::error!(error = %e, "gRPC server exited with error");
            });
        watcher.abort();
    });
    tracing::info!(grpc_addrs = ?grpc_bound_addrs, "windowed runtime: gRPC server task spawned");

    Ok((
        Some(network_rt),
        vec![handle],
        Some(degradation_notices),
        grpc_bound_addrs,
    ))
}

/// Wait for the takeover, then bind every address (retrying while the old
/// instance releases them). The loopback address must bind or the gate fails
/// (shutting this instance down); a Tailscale address that never binds is
/// retried by the address manager. `None` when the takeover failed.
async fn bind_after_handoff(
    gate: &crate::operator::handoff::BindGate,
    addrs: &[std::net::SocketAddr],
) -> Option<Vec<std::net::TcpListener>> {
    use crate::operator::handoff::{BIND_RETRY, retry_bind};
    if !gate.wait().await {
        return None;
    }
    let mut listeners = Vec::with_capacity(addrs.len());
    for (i, addr) in addrs.iter().enumerate() {
        match retry_bind(BIND_RETRY, || bind_nonblocking(*addr)).await {
            Ok(l) => listeners.push(l),
            Err(e) if i == 0 => {
                gate.fail(&format!("gRPC: could not bind {addr}: {e}"));
                return None;
            }
            Err(e) => {
                tracing::warn!(addr = %addr, error = %e, "gRPC: failed to bind Tailscale address")
            }
        }
    }
    Some(listeners)
}

fn bind_nonblocking(addr: std::net::SocketAddr) -> std::io::Result<std::net::TcpListener> {
    crate::net_addrs::bind_listener(
        addr,
        #[cfg(test)]
        None,
    )
}

type CutFuture = Pin<Box<dyn std::future::Future<Output = ()> + Send>>;
type IoPoll<T> = Poll<std::io::Result<T>>;

/// An accepted gRPC connection. A tailnet one fails its reads and flushes
/// (h2 may wait on a full write buffer before reading) once Remote agents
/// turns off, so tonic drops it and the session disconnects: accepted
/// streams are otherwise out of reach. Loopback has no `cut`.
struct CutStream {
    io: tokio::net::TcpStream,
    cut: Option<CutFuture>,
}

impl CutStream {
    /// Fails once cut, and stays cut: an always-ready future replaces the spent one.
    fn alive(&mut self, cx: &mut Context<'_>) -> std::io::Result<()> {
        if let Some(cut) = &mut self.cut
            && cut.as_mut().poll(cx).is_ready()
        {
            self.cut = Some(Box::pin(std::future::poll_fn(|_| Poll::Ready(()))));
            return Err(std::io::ErrorKind::ConnectionAborted.into());
        }
        Ok(())
    }
}

impl tokio::io::AsyncRead for CutStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> IoPoll<()> {
        self.alive(cx)?;
        Pin::new(&mut self.io).poll_read(cx, buf)
    }
}

impl tokio::io::AsyncWrite for CutStream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> IoPoll<usize> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> IoPoll<()> {
        self.alive(cx)?;
        Pin::new(&mut self.io).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> IoPoll<()> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }
}

impl tonic::transport::server::Connected for CutStream {
    type ConnectInfo = tonic::transport::server::TcpConnectInfo;
    fn connect_info(&self) -> Self::ConnectInfo {
        self.io.connect_info()
    }
}

/// Accept connections on `listener` and forward them to the gRPC server until
/// the server stops reading or `cut` ends.
async fn accept_into(
    listener: tokio::net::TcpListener,
    tx: tokio::sync::mpsc::Sender<std::io::Result<CutStream>>,
    cut: Option<Cut>,
) {
    let ended = cut_off(cut.clone());
    tokio::pin!(ended);
    loop {
        let accepted = tokio::select! {
            accepted = listener.accept() => accepted,
            _ = &mut ended => return,
        };
        match accepted {
            Ok((io, _)) => {
                let cut = cut.clone().map(|c| Box::pin(cut_off(Some(c))) as CutFuture);
                if tx.send(Ok(CutStream { io, cut })).await.is_err() {
                    return;
                }
            }
            Err(e) => {
                tracing::warn!(error = %e, "gRPC: accept error");
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        }
    }
}

/// Render the non-secret startup banner printed to stdout once the network
/// listeners are up.
///
/// The runtime otherwise emits nothing on stdout unless `TZE_HUD_LOG` is set
/// (tracing is gated on that env var), so a fresh operator has no way to learn
/// where the runtime is listening or how to attach. This banner makes the
/// runtime self-describing on first run.
///
/// **Security invariant:** this function deliberately takes *only* bound socket
/// addresses. The PSK (and every other credential) is not in scope here, so the
/// banner is provably incapable of leaking a secret — see the unit tests. When
/// a service is disabled, its address is passed as `None` and rendered as
/// `disabled` rather than a bogus endpoint.
pub(super) fn render_startup_banner(
    grpc_addrs: &[std::net::SocketAddr],
    mcp_addrs: &[std::net::SocketAddr],
    hotkeys: &[(
        tze_hud_scene::config::ChordRole,
        crate::operator::status::HotkeyStatus,
    )],
) -> String {
    const RULE: &str = "────────────────────────────────────────────────────────────────────";
    let mut lines: Vec<String> = Vec::with_capacity(7);
    lines.push(RULE.to_string());
    lines.push(" tze_hud runtime ready".to_string());
    if grpc_addrs.is_empty() {
        lines.push("   gRPC   : disabled".to_string());
    }
    for addr in grpc_addrs {
        lines.push(format!("   gRPC   : {addr}"));
    }
    if mcp_addrs.is_empty() {
        lines.push("   MCP    : disabled".to_string());
    }
    for addr in mcp_addrs {
        lines.push(format!(
            "   MCP    : {}   (auth: Authorization: Bearer <agent PSK>)",
            mcp_endpoint_url(*addr)
        ));
    }
    lines.extend(
        hotkeys
            .iter()
            .filter_map(|(role, status)| status.banner_line(*role)),
    );
    lines.push("   attach : invoke the `hud-projection` skill in an LLM session".to_string());
    lines.push("            see docs/QUICKSTART.md".to_string());
    lines.push(RULE.to_string());
    lines.join("\n")
}

/// The MCP HTTP endpoint URL for a bound/configured address.
///
/// Single source of truth for the MCP URL shape, shared by the startup banner
/// and `--print-attach-info` (`render_attach_info`) so the two can never drift.
/// This is a pure formatter: it reports `addr` verbatim (the banner deliberately
/// advertises the genuine bound addresses).
pub(super) fn mcp_endpoint_url(addr: std::net::SocketAddr) -> String {
    format!("http://{addr}/mcp")
}

/// Render the human-readable **attach info** block printed by the native
/// `--print-attach-info` flag.
///
/// This is the single source of truth for the attach block: the MCP endpoint
/// URL, the bearer-PSK auth rule, and a paste-ready MCP client config
/// JSON snippet. It runs *without starting the runtime*, so it takes the
/// configured (not yet bound) addresses that the runtime would use.
///
/// **Security invariant:** like `render_startup_banner`, this function takes
/// *only* socket addresses and the config path — never the PSK or any other
/// credential. The PSK is always a placeholder in the printed snippet, so the
/// block is provably incapable of leaking a secret (see the unit tests).
///
/// A disabled service (`--mcp-port 0` / `--grpc-port 0`) is passed as `None` and
/// rendered as `disabled`. When MCP is disabled there is nothing to attach to,
/// so the JSON snippet is omitted with an explanatory line.
pub fn render_attach_info(
    mcp_addr: Option<std::net::SocketAddr>,
    grpc_addr: Option<std::net::SocketAddr>,
    config_path: Option<&str>,
) -> String {
    const RULE: &str =
        "────────────────────────────────────────────────────────────────────────────";
    let mut lines: Vec<String> = Vec::new();
    lines.push(RULE.to_string());
    lines.push(" tze_hud — ATTACH INFO  (point your LLM session's MCP client here)".to_string());
    lines.push(RULE.to_string());

    match mcp_addr {
        Some(addr) => lines.push(format!(" MCP endpoint : {}", mcp_endpoint_url(addr))),
        None => lines.push(" MCP endpoint : disabled (--mcp-port 0)".to_string()),
    }
    match grpc_addr {
        Some(addr) => lines.push(format!(" gRPC         : {addr}")),
        None => lines.push(" gRPC         : disabled (--grpc-port 0)".to_string()),
    }
    match config_path {
        Some(path) => lines.push(format!(" config       : {path}")),
        None => lines.push(" config       : (none resolved — using flag/env defaults)".to_string()),
    }

    lines.push(String::new());
    lines.push(
        " Auth: every MCP request must send your agent's paired PSK as a bearer token:".to_string(),
    );
    lines.push("     Authorization: Bearer <your agent's PSK>".to_string());

    lines.push(String::new());
    lines.push(" Identity and permissions:".to_string());
    lines.push(
        "   The MCP Authorization: Bearer PSK identifies your agent; its [agents.<id>]".to_string(),
    );
    lines.push(
        "   allow list must include \"portal\" (agents.toml next to the config holds".to_string(),
    );
    lines.push("   each agent's PSK SHA-256 and allow list).".to_string());
    lines.push("   (This command never prints the PSK value itself.)".to_string());

    lines.push(String::new());
    match mcp_addr {
        Some(addr) => {
            let url = mcp_endpoint_url(addr);
            lines.push(
                " Paste-ready MCP client config (e.g. .mcp.json / settings.json):".to_string(),
            );
            // PSK is a placeholder — never the real value.
            for jline in [
                "   {".to_string(),
                "     \"mcpServers\": {".to_string(),
                "       \"tze-hud-runtime\": {".to_string(),
                "         \"type\": \"http\",".to_string(),
                format!("         \"url\": \"{url}\","),
                "         \"headers\": {".to_string(),
                "           \"Authorization\": \"Bearer <your agent's PSK>\"".to_string(),
                "         }".to_string(),
                "       }".to_string(),
                "     }".to_string(),
                "   }".to_string(),
            ] {
                lines.push(jline);
            }
            lines.push(String::new());
            lines.push(
                " Then, in the LLM session, invoke the `hud-projection` skill and 'attach' —"
                    .to_string(),
            );
            lines.push(" see docs/QUICKSTART.md for the full attach walkthrough.".to_string());
        }
        None => {
            lines.push(
                " MCP is disabled, so there is no endpoint to attach to. Re-run with a non-zero"
                    .to_string(),
            );
            lines.push(" --mcp-port (default 9090) to expose the MCP client surface.".to_string());
        }
    }
    lines.push(RULE.to_string());
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::super::test_support::make_shared_state;
    use super::*;
    use crate::operator::status::HotkeyStatus;
    use tze_hud_scene::config::ChordRole;

    #[test]
    fn startup_banner_states_hotkey_failure() {
        let failed = HotkeyStatus::Failed {
            chord: "Ctrl+Shift+F12".into(),
            reason: "in use".into(),
        };
        let ok = HotkeyStatus::Registered {
            chord: "Ctrl+Shift+F11".into(),
        };
        let banner = render_startup_banner(
            &[],
            &[],
            &[(ChordRole::Pause, failed), (ChordRole::Panel, ok)],
        );
        assert!(banner.contains("NOT registered") && banner.contains("Ctrl+Shift+F12"));
        assert!(banner.contains("panel  : Ctrl+Shift+F11 opens the control panel"));
        let none =
            render_startup_banner(&[], &[], &[(ChordRole::Pause, HotkeyStatus::NotApplicable)]);
        assert!(!none.contains("safe   :"));
    }

    /// The banner must never contain the PSK, even when one is configured.
    /// `render_startup_banner` takes only bound addresses (never the secret),
    /// so this holds by construction; the test guards against future edits that
    /// might thread a credential through the banner.
    #[test]
    fn startup_banner_never_contains_psk() {
        let psk = "SUPER-SECRET-PSK-2f9c1a7e-do-not-leak";
        // Simulate a fully-configured runtime with a PSK set in the environment.
        let grpc: std::net::SocketAddr = "127.0.0.1:50051".parse().unwrap();
        let mcp: std::net::SocketAddr = "127.0.0.1:9090".parse().unwrap();
        let banner = render_startup_banner(&[grpc], &[mcp], &[]);
        assert!(
            !banner.contains(psk),
            "startup banner must not leak the PSK; banner was:\n{banner}"
        );
        // Also assert the banner carries the useful, non-secret discovery info.
        assert!(banner.contains("127.0.0.1:50051"), "gRPC addr missing");
        assert!(
            banner.contains("http://127.0.0.1:9090/mcp"),
            "MCP URL missing"
        );
        assert!(banner.contains("hud-projection"), "attach hint missing");
        assert!(
            banner.contains("docs/QUICKSTART.md"),
            "Quickstart link missing"
        );
        assert!(
            !banner.contains("scripts/"),
            "attach hint must not recommend an obsolete script"
        );
        assert!(banner.contains("tze_hud runtime ready"), "header missing");
    }

    /// The paste-ready snippet carries a PSK placeholder, never a real value
    /// (`render_attach_info` takes no PSK, so this placeholder is the guard).
    #[test]
    fn attach_info_uses_psk_placeholder() {
        let mcp: std::net::SocketAddr = "127.0.0.1:9090".parse().unwrap();
        let grpc: std::net::SocketAddr = "127.0.0.1:50051".parse().unwrap();
        let info = render_attach_info(Some(mcp), Some(grpc), Some("/etc/tze_hud/config.toml"));
        assert!(
            info.contains("Bearer <your agent's PSK>"),
            "snippet must use a PSK placeholder:\n{info}"
        );
    }

    /// When `grpc_port == 0`, `start_network_services` must return `None` for
    /// the runtime and an empty handle list (compositor-only mode).
    #[test]
    fn start_network_services_grpc_port_zero_returns_no_runtime() {
        let shared_state = make_shared_state();
        let ctx: SharedRuntimeContext = Arc::new(RuntimeContext::headless_default());
        let (rt, handles, degradation_notices, grpc_addrs) =
            start_network_services(0, Default::default(), shared_state, ctx)
                .expect("start_network_services should not fail for port 0");
        assert!(
            rt.is_none(),
            "grpc_port=0 must not create a NetworkRuntime (compositor-only)"
        );
        assert!(
            handles.is_empty(),
            "grpc_port=0 must not spawn any network task handles"
        );
        assert!(
            degradation_notices.is_none(),
            "grpc_port=0 has no session, so no degradation notice sender"
        );
        assert!(
            grpc_addrs.is_empty(),
            "grpc_port=0 must not report a bound gRPC address"
        );
    }

    /// When `grpc_port != 0`, `start_network_services` must return `Some` for
    /// the runtime and at least one spawned task handle.
    #[test]
    fn start_network_services_nonzero_port_returns_runtime_and_handle() {
        let shared_state = make_shared_state();
        let ctx: SharedRuntimeContext = Arc::new(RuntimeContext::headless_default());
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("failed to allocate ephemeral listener");
        let port = listener.local_addr().unwrap().port();
        assert!(
            start_network_services(port, Default::default(), shared_state.clone(), ctx.clone())
                .is_err(),
            "production startup must reject an occupied loopback port"
        );
        let (rt, handles, degradation_notices, grpc_addrs) = start_network_services_on_listener(
            listener,
            Default::default(),
            shared_state,
            ctx,
            Default::default(),
            None,
        )
        .expect("start_network_services should not error for a valid port");
        assert!(
            rt.is_some(),
            "non-zero grpc_port must create a NetworkRuntime"
        );
        assert!(
            !handles.is_empty(),
            "non-zero grpc_port must spawn at least one network task handle"
        );
        assert!(
            degradation_notices.is_some(),
            "non-zero grpc_port must expose the transactional degradation notice lane"
        );
        assert_eq!(
            grpc_addrs.first().map(|a| a.port()),
            Some(port),
            "non-zero grpc_port must report the genuine bound gRPC address"
        );
        // Abort the spawned task so the test doesn't leave a lingering server.
        for h in handles {
            h.abort();
        }
    }

    // Positive fixtures keep the OS-selected listener owned until the shared
    // enabled startup adopts it; releasing only its port would leave a race.

    /// `start_network_services` binds loopback and must succeed, not just avoid
    /// erroring on an early-exit code path.
    #[test]
    fn start_network_services_loopback_default_binds_successfully() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0")
            .expect("failed to allocate ephemeral listener for loopback bind test");
        let shared_state = make_shared_state();
        let ctx: SharedRuntimeContext = Arc::new(RuntimeContext::headless_default());
        let defaults = tze_hud_scene::PublicationDefaults::new(30_000);
        let scene = Arc::clone(&shared_state.blocking_lock().scene);
        scene.blocking_lock().zone_registry = tze_hud_scene::ZoneRegistry::with_defaults();
        let (rt, handles, _, grpc_addrs) = start_network_services_on_listener(
            listener,
            tze_hud_scene::config::AgentDirectory::unrestricted("bootstrap-key").shared(),
            shared_state,
            ctx,
            defaults.clone(),
            None,
        )
        .expect("loopback startup must adopt the owned ephemeral listener");
        assert!(rt.is_some(), "loopback bind must create a NetworkRuntime");
        assert!(!handles.is_empty(), "loopback bind must spawn task handles");
        let verify_live_default = async {
            use tze_hud_protocol::proto::session::client_message::Payload;
            use tze_hud_protocol::proto::session::server_message::Payload as ServerPayload;
            use tze_hud_protocol::proto::session::{ClientMessage, Publish, SessionInit};
            use tze_hud_protocol::proto::{
                NotificationActionProto, NotificationPayload, ZoneContent,
            };

            let mut client =
                tze_hud_protocol::proto::session::hud_session_client::HudSessionClient::connect(
                    format!("http://{}", grpc_addrs[0]),
                )
                .await
                .expect("the real gRPC server accepts a transport connection");
            let (tx, rx) = tokio::sync::mpsc::channel(8);
            tx.send(ClientMessage {
                sequence: 1,
                payload: Some(Payload::SessionInit(SessionInit {
                    agent_id: "bootstrap".into(),
                    auth_credential: Some(tze_hud_protocol::auth::psk_credential("bootstrap-key")),
                })),
                ..Default::default()
            })
            .await
            .unwrap();
            let mut stream = client
                .session(tokio_stream::wrappers::ReceiverStream::new(rx))
                .await
                .unwrap()
                .into_inner();
            assert!(matches!(
                stream.message().await.unwrap().unwrap().payload,
                Some(ServerPayload::SessionEstablished(_))
            ));
            assert!(matches!(
                stream.message().await.unwrap().unwrap().payload,
                Some(ServerPayload::DegradationNotice(_))
            ));
            for (sequence, ms) in [(2, 30_000), (3, 120_000)] {
                defaults.set_answer_window_ms(ms);
                let now = scene.lock().await.now_wall_us();
                let content = ZoneContent {
                    payload: Some(
                        tze_hud_protocol::proto::zone_content::Payload::Notification(
                            NotificationPayload {
                                text: "Choose".into(),
                                actions: vec![NotificationActionProto {
                                    copy: None,
                                    reply: None,
                                    label: "Yes".into(),
                                    callback_id: "yes".into(),
                                    url: String::new(),
                                }],
                                ..Default::default()
                            },
                        ),
                    ),
                };
                tx.send(ClientMessage {
                    sequence,
                    payload: Some(Payload::Publish(Publish {
                        surface: "zone:notification-area".into(),
                        content: Some(content),
                        ..Default::default()
                    })),
                    ..Default::default()
                })
                .await
                .unwrap();
                let result = stream.message().await.unwrap().unwrap();
                assert!(matches!(result.payload, Some(ServerPayload::RequestResult(r)) if r.ok));
                let scene = scene.lock().await;
                let expiry = scene.zone_registry.active_publishes["notification-area"]
                    .last()
                    .unwrap()
                    .expires_at_wall_us
                    .unwrap();
                assert!(expiry >= now + u64::from(ms) * 1_000);
                assert!(expiry <= scene.now_wall_us() + u64::from(ms) * 1_000);
            }
        };
        rt.as_ref().unwrap().rt.block_on(async {
            tokio::time::timeout(std::time::Duration::from_secs(5), verify_live_default)
                .await
                .expect("bootstrap session must finish");
        });
        for h in handles {
            h.abort();
        }
    }

    /// Remote agents off ends an open tailnet gRPC stream (its session
    /// disconnects and its held content is reclaimed: resident sessions hold
    /// no leases since T5, and cleanup clears their publications at once) and
    /// refuses tailnet connects, IPv4 and IPv6, while a loopback stream keeps
    /// working; on late-binds the tailnet again.
    #[test]
    fn remote_agents_off_ends_tailnet_grpc_streams() {
        use tze_hud_protocol::proto::session::client_message::Payload;
        use tze_hud_protocol::proto::session::server_message::Payload as Reply;
        use tze_hud_protocol::proto::session::{ClientMessage, Heartbeat, Publish, SessionInit};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let loopback = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (fixture, mut control) = crate::net_addrs::tailnet_fixture();
        fixture.already_bound.lock().unwrap().clear();
        control
            .fail
            .store(false, std::sync::atomic::Ordering::Release);
        let (state, remote) = (make_shared_state(), RemoteAgents::default());
        let grpc_binds: Arc<std::sync::Mutex<Vec<std::net::SocketAddr>>> = Arc::default();
        let (rt, handles, _, _) = start_enabled_network_services(
            loopback.port(),
            tze_hud_scene::config::AgentDirectory::unrestricted("k").shared(),
            state.clone(),
            Arc::new(RuntimeContext::headless_default()),
            Default::default(),
            Default::default(),
            None,
            Arc::clone(&grpc_binds),
            remote.clone(),
            Some(listener),
            Some(fixture),
        )
        .unwrap();
        let msg = |sequence, payload| ClientMessage {
            sequence,
            payload: Some(payload),
            ..Default::default()
        };
        rt.as_ref().unwrap().rt.block_on(async {
            let session = async |addr: std::net::SocketAddr, agent: &str| {
                let mut client =
                    tze_hud_protocol::proto::session::hud_session_client::HudSessionClient::connect(
                        format!("http://{addr}"),
                    )
                    .await
                    .unwrap();
                let (tx, rx) = tokio::sync::mpsc::channel(8);
                let init = SessionInit {
                    agent_id: agent.into(),
                    auth_credential: Some(tze_hud_protocol::auth::psk_credential("k")),
                };
                tx.send(msg(1, Payload::SessionInit(init))).await.unwrap();
                let rx = tokio_stream::wrappers::ReceiverStream::new(rx);
                let mut stream = client.session(rx).await.unwrap().into_inner();
                let established = stream.message().await.unwrap().unwrap().payload;
                assert!(matches!(established, Some(Reply::SessionEstablished(_))));
                (tx, stream)
            };
            let v4 = control.next_bound(control.v4).await;
            control
                .addresses
                .send(vec![control.v4, control.v6])
                .unwrap();
            let v6 = control.next_bound(control.v6).await;
            let (local_tx, mut local) = session(loopback, "local").await;
            let (tailnet_tx, mut tailnet) = session(v4, "remote").await;
            let scene = Arc::clone(&state.lock().await.scene);
            scene.lock().await.zone_registry = tze_hud_scene::ZoneRegistry::with_defaults();
            let t = tze_hud_protocol::proto::zone_content::Payload::StreamText("held".into());
            let content = Some(tze_hud_protocol::proto::ZoneContent { payload: Some(t) });
            let (surface, rest) = ("zone:subtitle".into(), Default::default());
            let publish = Payload::Publish(Publish {
                surface,
                content,
                ..rest
            });
            tailnet_tx.send(msg(2, publish)).await.unwrap();
            while !matches!(tailnet.message().await.unwrap().unwrap().payload,
                Some(Reply::RequestResult(r)) if r.ok)
            {}
            let held = async || {
                let scene = scene.lock().await;
                scene
                    .zone_registry
                    .active_publishes
                    .contains_key("subtitle")
            };
            assert!(held().await);
            remote.set(false);
            let second = std::time::Duration::from_secs(1);
            tokio::time::timeout(second, async {
                while let Ok(Some(_)) = tailnet.message().await {}
                while state.lock().await.sessions.session_count() > 1 || held().await {
                    tokio::task::yield_now().await;
                }
                while [v4, v6]
                    .iter()
                    .any(|a| std::net::TcpStream::connect(a).is_ok())
                {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("tailnet stream ended, its session and content left, connects are refused");
            assert_eq!(*grpc_binds.lock().unwrap(), [loopback]);
            let beat = Payload::Heartbeat(Heartbeat {
                timestamp_mono_us: 2,
            });
            local_tx.send(msg(2, beat)).await.unwrap();
            while !matches!(
                local.message().await.unwrap().unwrap().payload,
                Some(Reply::Heartbeat(_))
            ) {}

            remote.set(true);
            control.next_bound(control.v4).await;
        });
        for h in handles {
            h.abort();
        }
    }

    /// A handed-over instance starts while the old one still holds the port:
    /// startup succeeds without binding, and the listener comes up only once
    /// the gate opens and the port is free.
    #[test]
    fn deferred_bind_waits_for_the_gate_and_the_old_listener() {
        let old = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = old.local_addr().unwrap().port();
        let gate = crate::operator::handoff::BindGate::closed();
        let (fixture, mut control) = crate::net_addrs::tailnet_fixture();
        let grpc_binds: Arc<std::sync::Mutex<Vec<std::net::SocketAddr>>> = Arc::default();
        let (rt, handles, _, reported) = start_enabled_network_services(
            port,
            Default::default(),
            make_shared_state(),
            Arc::new(RuntimeContext::headless_default()),
            Default::default(),
            tze_hud_scene::render_wake::RenderWakeNotifier::default(),
            Some(gate.clone()),
            Arc::clone(&grpc_binds),
            Default::default(),
            None,
            Some(fixture),
        )
        .expect("deferred start must not need the port");
        assert!(
            reported.is_empty(),
            "planned handoff binds must not be advertised"
        );
        assert!(grpc_binds.lock().unwrap().is_empty());
        let reachable = || std::net::TcpStream::connect(("127.0.0.1", port)).is_ok();
        gate.open();
        // Still the old listener's: nothing of ours is accepting yet.
        std::thread::sleep(std::time::Duration::from_millis(300));
        drop(old);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        // Connecting succeeds against the old listener's backlog only while it
        // lives; after it is dropped, success means the new listener is up.
        while !reachable() {
            assert!(
                std::time::Instant::now() < deadline,
                "never bound after the old one let go"
            );
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        rt.as_ref().unwrap().rt.block_on(async {
            control
                .addresses
                .send(vec![control.v4, control.v6])
                .unwrap();
            assert_eq!(control.next_attempt().await, (control.v6, None));
            assert_eq!(
                grpc_binds.lock().unwrap().as_slice(),
                &[std::net::SocketAddr::from(([127, 0, 0, 1], port))]
            );
            control
                .fail
                .store(false, std::sync::atomic::Ordering::Release);
            control
                .addresses
                .send(vec![control.v4, control.v6])
                .unwrap();
            let late = control.next_bound(control.v6).await;
            assert!(late.is_ipv6());
            let mut client =
                tze_hud_protocol::proto::session::hud_session_client::HudSessionClient::connect(
                    format!("http://{late}"),
                )
                .await
                .expect("late v6 must feed the same real gRPC server");
            let response = client
                .session(tokio_stream::iter([
                    tze_hud_protocol::proto::session::ClientMessage::default(),
                ]))
                .await
                .expect("late listener must dispatch the session RPC")
                .into_inner()
                .message()
                .await
                .unwrap()
                .unwrap();
            assert!(
                matches!(
                    response.payload,
                    Some(
                        tze_hud_protocol::proto::session::server_message::Payload::SessionError(_)
                    )
                ),
                "the real session handler must reject the missing handshake"
            );
            assert!(grpc_binds.lock().unwrap().contains(&late));
        });
        for h in handles {
            h.abort();
        }
        drop(rt);
    }
}
