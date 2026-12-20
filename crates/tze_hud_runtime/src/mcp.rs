//! MCP HTTP listeners share the canonical scene with gRPC, and the portal
//! hub with the window driver. Shutdown stops listeners and in-flight requests.

use std::net::SocketAddr;
use std::sync::Arc;

use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tracing::Instrument;
use tze_hud_mcp::{McpConfig, McpServer};
use tze_hud_scene::config::SharedAgents;
use tze_hud_scene::graph::SceneGraph;

use crate::net_addrs::{Cut, cut_off};
use crate::operator::status::StatusSource;
use crate::threads::ShutdownToken;

type ScopeCloseCallback = Arc<dyn Fn(String) + Send + Sync>;

/// Runtime handle that ends one MCP session scope (and any linked sibling)
/// through `.4`'s `McpServer::release_session`, used by the dock row `×`.
#[derive(Clone, Default)]
pub struct ScopeCloseHandle(Arc<std::sync::OnceLock<ScopeCloseCallback>>);

impl std::fmt::Debug for ScopeCloseHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ScopeCloseHandle")
            .field("installed", &self.0.get().is_some())
            .finish()
    }
}

impl ScopeCloseHandle {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn close(&self, namespace: String) -> bool {
        let Some(handler) = self.0.get() else {
            return false;
        };
        handler(namespace);
        true
    }

    pub(crate) fn install(&self, handler: Arc<dyn Fn(String) + Send + Sync>) {
        let _ = self.0.set(handler);
    }
}

// ─── MCP lifecycle ────────────────────────────────────────────────────────────

/// Read-only `RasterLookup` adapter backed by the shared `ResourceStore`.
/// Uses `ResourceStore`'s lock-free sharded dedup index so MCP calls never
/// contend on `SharedState` or invert the `SceneGraph` -> `PairingState` lock order.
#[derive(Clone)]
pub(crate) struct ResourceStoreRasterLookup {
    store: tze_hud_resource::ResourceStore,
}

impl std::fmt::Debug for ResourceStoreRasterLookup {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ResourceStoreRasterLookup")
            .finish_non_exhaustive()
    }
}

impl ResourceStoreRasterLookup {
    pub(crate) fn new(store: tze_hud_resource::ResourceStore) -> Self {
        Self { store }
    }
}

impl tze_hud_scene::RasterLookup for ResourceStoreRasterLookup {
    fn lookup_validated_raster(
        &self,
        id: &tze_hud_scene::ResourceId,
        auth: tze_hud_scene::config::agents::PairingAuthorization,
    ) -> Option<tze_hud_scene::ResidentRasterSource> {
        let stored_id = tze_hud_resource::ResourceId::from_bytes(*id.as_bytes());
        let raster = self.store.validated_raster(&stored_id)?;
        Some(tze_hud_scene::ResidentRasterSource::new(
            *id,
            raster.width,
            raster.height,
            Arc::clone(&raster.pixels),
            auth,
        ))
    }
}

/// Configuration for the runtime MCP HTTP server.
///
/// Analogous to [`crate::windowed::WindowedConfig`] but scoped to MCP.
/// Created internally by the windowed runtime from `WindowedConfig` fields.
#[derive(Debug, Clone)]
pub struct McpServerConfig {
    /// Actual once-per-runtime startup producers; absent means unavailable.
    pub startup: Option<crate::operator::diagnostics::StartupDiagnostics>,
    /// The renderer's admission-time text measurement behind `clipped` in
    /// publish replies; `None` reports nothing.
    pub text_fit: Option<Arc<dyn tze_hud_scene::TextFit>>,
    /// Platform foreground-window resolver for `callout:overlay` admission.
    pub foreground_resolver: Option<Arc<dyn tze_hud_scene::ForegroundWindowResolver>>,
    /// Read-only pairing-verified raster lookup for `image` blocks.
    pub raster_lookup: Option<Arc<dyn tze_hud_scene::RasterLookup>>,
    /// Implicit widget duration from the same resolved startup theme as the compositor.
    pub widget_transition_ms: u32,
    /// Same live omission default as the production gRPC service.
    pub publication_defaults: tze_hud_scene::PublicationDefaults,
    /// Addresses to listen on, one listener each. The windowed runtime passes
    /// loopback plus the local Tailscale addresses (see [`crate::net_addrs`]).
    pub bind_addrs: Vec<SocketAddr>,

    /// When `Some(port)`, follow local address-change notifications and add
    /// missing Tailscale listeners on `port`, retrying failed binds only.
    pub late_tailnet_port: Option<u16>,

    /// Live credential → agent directory for MCP authentication and the
    /// `allow` gate, shared with gRPC. The bearer token must be a paired
    /// agent's PSK; the agent's namespace is its id.
    pub agents: SharedAgents,

    /// Present-frame counters reported by `/admin/status` (`frames_presented`
    /// is null without them).
    pub presents: Option<Arc<crate::idle_efficiency::IdleEfficiencyCounters>>,

    /// Admin-only surface observations (all UI blocks are null without it).
    pub surfaces: Option<crate::operator::surface_status::SurfaceProbe>,

    /// Compositor capture channel behind `/admin/screenshot`; the endpoint
    /// answers 503 without one (no display to read from).
    pub capture: Option<crate::operator::screenshot::CaptureEndpoint>,

    /// Relaunch behind `POST /admin/restart`; the endpoint answers 503
    /// without one.
    pub restart: Option<crate::operator::handoff::RestartHandle>,

    /// Self-update behind `POST /admin/update`; the endpoint answers 503
    /// without one.
    pub update: Option<crate::operator::update::UpdateHandle>,

    /// Set on a handed-over instance: listeners are bound only once the gate
    /// opens (the old instance still holds the ports), retrying for
    /// [`crate::operator::handoff::BIND_RETRY`].
    pub bind_gate: Option<crate::operator::handoff::BindGate>,

    /// First-run pairing behind `POST /pair`; the route answers
    /// `PAIRING_CLOSED` without one.
    pub pairing: Option<Arc<crate::pairing::Pairing>>,

    /// Live design tokens: `/admin/status` reports their last config reload.
    pub appearance: Option<Arc<crate::Appearance>>,
}

/// Return the bound addresses in configuration order. The loopback bind is mandatory.
pub async fn start_mcp_http_server(
    scene: Arc<Mutex<SceneGraph>>,
    config: McpServerConfig,
    shutdown: ShutdownToken,
    portals: Option<tze_hud_mcp::PortalHandle>,
) -> std::io::Result<(tokio::task::JoinHandle<()>, Vec<SocketAddr>)> {
    start_mcp_http_server_with_render_wake(
        scene,
        config,
        shutdown,
        portals,
        tze_hud_scene::render_wake::RenderWakeNotifier::default(),
        tze_hud_scene::render_wake::RenderWakeNotifier::default(),
        Arc::new(std::sync::atomic::AtomicBool::new(false)),
    )
    .await
}

pub async fn start_mcp_http_server_with_render_wake(
    scene: Arc<Mutex<SceneGraph>>,
    config: McpServerConfig,
    shutdown: ShutdownToken,
    portals: Option<tze_hud_mcp::PortalHandle>,
    render_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    portal_ingress_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    safe_mode: Arc<std::sync::atomic::AtomicBool>,
) -> std::io::Result<(tokio::task::JoinHandle<()>, Vec<SocketAddr>)> {
    start_mcp_http_server_with_scope_closer(
        scene,
        config,
        shutdown,
        portals,
        render_wake,
        portal_ingress_wake,
        safe_mode,
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn start_mcp_http_server_with_scope_closer(
    scene: Arc<Mutex<SceneGraph>>,
    config: McpServerConfig,
    shutdown: ShutdownToken,
    portals: Option<tze_hud_mcp::PortalHandle>,
    render_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    portal_ingress_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    safe_mode: Arc<std::sync::atomic::AtomicBool>,
    scope_closer: Option<ScopeCloseHandle>,
) -> std::io::Result<(tokio::task::JoinHandle<()>, Vec<SocketAddr>)> {
    start_mcp_http_server_inner(
        scene,
        config,
        shutdown,
        portals,
        render_wake,
        portal_ingress_wake,
        safe_mode,
        scope_closer,
        #[cfg(test)]
        None,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn start_mcp_http_server_inner(
    scene: Arc<Mutex<SceneGraph>>,
    config: McpServerConfig,
    shutdown: ShutdownToken,
    portals: Option<tze_hud_mcp::PortalHandle>,
    render_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    portal_ingress_wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    safe_mode: Arc<std::sync::atomic::AtomicBool>,
    scope_closer: Option<ScopeCloseHandle>,
    #[cfg(test)] mut tailnet_fixture: Option<crate::net_addrs::TailnetFixture>,
) -> std::io::Result<(tokio::task::JoinHandle<()>, Vec<SocketAddr>)> {
    // The first address is loopback and must bind; a Tailscale address that
    // fails to bind is skipped with a warning. A handed-over instance binds
    // later, from the accept task (see `bind_gate`).
    let mut listeners = Vec::with_capacity(config.bind_addrs.len());
    let mut local_addrs = Vec::new();
    if config.bind_gate.is_none() {
        for (i, addr) in config.bind_addrs.iter().enumerate() {
            // Bound through std, whose sockets are not inheritable on Windows:
            // a restart's child process must not keep this listening socket
            // (and so the port) alive after this process exits.
            match crate::net_addrs::bind_listener(
                *addr,
                #[cfg(test)]
                None,
            )
            .and_then(TcpListener::from_std)
            {
                Ok(l) => listeners.push(l),
                Err(e) if i == 0 => return Err(e),
                Err(e) => {
                    tracing::warn!(addr = %addr, error = %e, "MCP HTTP: failed to bind address")
                }
            }
        }
        local_addrs = listeners
            .iter()
            .map(TcpListener::local_addr)
            .collect::<std::io::Result<Vec<_>>>()?;
        for addr in &local_addrs {
            tracing::info!(addr = %addr, "MCP HTTP listener bound");
        }
    }
    crate::operator::status::process_start();
    // In deferred mode this fills in as the listeners bind. Pairing reads
    // the same list for the address it shows and hands out.
    let binds = match &config.pairing {
        Some(pairing) => pairing.binds(&local_addrs),
        None => Arc::new(std::sync::Mutex::new(local_addrs.clone())),
    };
    let admin_scene = Arc::clone(&scene);
    let mut server_builder = McpServer::with_shared_scene(scene)
        .with_config(McpConfig {
            agents: config.agents.clone(),
            widget_transition_ms: config.widget_transition_ms,
            publication_defaults: config.publication_defaults.clone(),
        })
        .with_render_wake_notifier(render_wake)
        .with_portal_ingress_wake_notifier(portal_ingress_wake.clone())
        .with_safe_mode(Arc::clone(&safe_mode));
    if let Some(tx) = portals.clone() {
        server_builder = server_builder.with_portals(tx);
    }
    if let Some(fit) = config.text_fit.clone() {
        server_builder = server_builder.with_text_fit(fit);
    }
    if let Some(resolver) = config.foreground_resolver.clone() {
        server_builder = server_builder.with_foreground_resolver(resolver);
    }
    if let Some(lookup) = config.raster_lookup.clone() {
        server_builder = server_builder.with_raster_lookup(lookup);
    }
    let server = Arc::new(server_builder);
    if let (Some(restart), Some(hub)) = (&config.restart, &portals) {
        let live = crate::operator::handoff::Live {
            update: crate::operator::update::UpdateHandle::record(config.update.as_ref()),
            server: server.clone(),
            portals: hub.clone(),
            agents: config.agents.clone(),
            wake: portal_ingress_wake,
            paused: safe_mode.clone(),
        };
        restart.install(live, config.bind_gate.as_ref());
    }
    if let Some(closer) = scope_closer {
        let mcp = Arc::clone(&server);
        let handle = tokio::runtime::Handle::current();
        closer.install(Arc::new(move |namespace: String| {
            let Some((agent, id)) = namespace.split_once(tze_hud_scene::scope::SCOPE_SEPARATOR)
            else {
                return;
            };
            let agent = agent.to_owned();
            let id = id.to_owned();
            let mcp = Arc::clone(&mcp);
            handle.spawn(async move {
                mcp.release_session(&agent, &id).await;
            });
        }));
    }
    let admin = Arc::new(StatusSource {
        scene: Some(Arc::clone(&admin_scene)),
        sessions: Some(Arc::clone(server.scopes())),
        portals: portals.clone(),
        startup: config.startup.clone(),
        agents: config.agents.clone(),
        safe_mode: Arc::clone(&safe_mode),
        presents: config.presents.clone(),
        surfaces: config.surfaces.clone(),
        capture: config.capture.clone(),
        restart: config.restart.clone(),
        update: config.update.clone(),
        pairing: config.pairing.clone(),
        appearance: config.appearance.clone(),
        firewall: match &config.pairing {
            Some(pairing) => pairing.firewall(),
            None => Arc::new(crate::firewall::FirewallProbe::system(
                Arc::clone(&binds),
                Default::default(),
                Vec::new(),
            )),
        },
        binds,
        log_path: crate::operator::logs::log_path(),
    });

    let mut loops = Vec::with_capacity(listeners.len() + 1);
    // Tailnet listeners (all but loopback) end with Remote agents' session.
    let session = tokio::sync::watch::channel(()).0;
    let cut = |i: usize| (i > 0 && config.late_tailnet_port.is_some()).then(|| session.subscribe());
    if let Some(gate) = config.bind_gate.clone() {
        loops.push(tokio::spawn(run_deferred_listeners(
            gate,
            config.bind_addrs.clone(),
            Arc::clone(&server),
            Arc::clone(&admin),
            shutdown.clone(),
            config.late_tailnet_port,
            #[cfg(test)]
            tailnet_fixture.take(),
        )));
    }
    for (i, (listener, addr)) in listeners
        .into_iter()
        .zip(local_addrs.iter().copied())
        .enumerate()
    {
        loops.push(tokio::spawn(run_accept_loop(
            listener,
            Arc::clone(&server),
            Arc::clone(&admin),
            shutdown.clone(),
            addr,
            cut(i),
            #[cfg(test)]
            None,
        )));
    }

    if config.bind_gate.is_none()
        && let Some(port) = config.late_tailnet_port
    {
        let tailnet = local_addrs.get(1..).unwrap_or_default().to_vec();
        loops.push(spawn_tailnet_watcher(
            port,
            server,
            admin,
            shutdown,
            (session, tailnet),
            #[cfg(test)]
            tailnet_fixture,
        ));
    }

    let handle = tokio::spawn(async move {
        for l in loops {
            let _ = l.await;
        }
    });

    Ok((handle, local_addrs))
}

/// Every successful bind shares the status/pairing list. Seed the manager
/// from that list after eager or deferred startup to avoid duplicate listeners.
/// Remote agents off ends `startup`'s session and drops its addresses.
fn spawn_tailnet_watcher(
    port: u16,
    server: Arc<McpServer>,
    admin: Arc<StatusSource>,
    shutdown: ShutdownToken,
    startup: (tokio::sync::watch::Sender<()>, Vec<SocketAddr>),
    #[cfg(test)] fixture: Option<crate::net_addrs::TailnetFixture>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        #[cfg(test)]
        let injected = fixture.as_ref().map(|fixture| fixture.bind.clone());
        let binds = || admin.binds.lock().unwrap_or_else(|e| e.into_inner());
        let switched = || {
            admin.firewall.forget();
            if let Some(p) = &admin.pairing {
                p.refresh_open_system_card();
            }
        };
        let remote = admin.pairing.as_ref().map(|p| p.remote.clone());
        let watcher = crate::net_addrs::serve_tailnet(
            remote.unwrap_or_default(),
            startup,
            || {
                switched();
                binds().iter().map(|a| a.ip()).collect()
            },
            |ip, cut| {
                let addr = SocketAddr::new(ip, port);
                match crate::net_addrs::bind_listener(
                    addr,
                    #[cfg(test)]
                    injected.as_ref(),
                )
                .and_then(TcpListener::from_std)
                {
                    Ok(listener) => {
                        let local = listener.local_addr().unwrap_or(addr);
                        tracing::info!(addr = %local, "MCP HTTP listener bound (address change/retry)");
                        binds().push(local);
                        switched();
                        let _task = tokio::spawn(run_accept_loop(
                            listener,
                            Arc::clone(&server),
                            Arc::clone(&admin),
                            shutdown.clone(),
                            local,
                            Some(cut.clone()),
                            #[cfg(test)]
                            injected.as_ref().map(|f| f.accepted.clone()),
                        ));
                        #[cfg(test)]
                        crate::net_addrs::InjectedBind::track(injected.as_ref(), local, _task);
                        Some(local)
                    }
                    Err(e) => {
                        tracing::warn!(addr = %addr, error = %e, "MCP HTTP: failed to bind Tailscale address");
                        None
                    }
                }
            },
            |cut| {
                tracing::info!(addrs = ?cut, "MCP HTTP: Remote agents off, tailnet listeners closed");
                binds().retain(|a| !cut.contains(a));
                switched();
            },
            #[cfg(test)]
            fixture,
        );
        tokio::select! {
            _ = watcher => {}
            _ = wait_shutdown(&shutdown) => {}
        }
    })
}

/// A handed-over instance: wait for the takeover, bind each listener (the old
/// instance may still be releasing the port), then serve them. The loopback
/// listener must bind or the gate fails and this instance shuts down.
/// Tailscale failures remain eligible for the address manager's retry.
async fn run_deferred_listeners(
    gate: crate::operator::handoff::BindGate,
    addrs: Vec<SocketAddr>,
    server: Arc<McpServer>,
    admin: Arc<StatusSource>,
    shutdown: ShutdownToken,
    late_tailnet_port: Option<u16>,
    #[cfg(test)] tailnet_fixture: Option<crate::net_addrs::TailnetFixture>,
) {
    use crate::operator::handoff::{BIND_RETRY, retry_bind};
    if !gate.wait().await {
        return;
    }
    let mut loops = Vec::new();
    let (session, mut tailnet) = (tokio::sync::watch::channel(()).0, Vec::new());
    for (i, addr) in addrs.iter().enumerate() {
        let bound = retry_bind(BIND_RETRY, || {
            let l = std::net::TcpListener::bind(addr)?;
            l.set_nonblocking(true)?;
            TcpListener::from_std(l)
        })
        .await;
        match bound {
            Ok(listener) => {
                let local = listener.local_addr().unwrap_or(*addr);
                tracing::info!(addr = %local, "MCP HTTP listener bound (after handoff)");
                let binds = &admin.binds;
                binds.lock().unwrap_or_else(|e| e.into_inner()).push(local);
                if let Some(pairing) = &admin.pairing {
                    pairing.refresh_open_system_card();
                }
                let cut = (i > 0 && late_tailnet_port.is_some()).then(|| session.subscribe());
                tailnet.extend(cut.as_ref().map(|_| local));
                loops.push(tokio::spawn(run_accept_loop(
                    listener,
                    Arc::clone(&server),
                    Arc::clone(&admin),
                    shutdown.clone(),
                    local,
                    cut,
                    #[cfg(test)]
                    None,
                )));
            }
            Err(e) if i == 0 => {
                gate.fail(&format!("MCP HTTP: could not bind {addr}: {e}"));
                return;
            }
            Err(e) => tracing::warn!(addr = %addr, error = %e, "MCP HTTP: failed to bind address"),
        }
    }
    if let Some(port) = late_tailnet_port {
        loops.push(spawn_tailnet_watcher(
            port,
            server,
            admin,
            shutdown,
            (session, tailnet),
            #[cfg(test)]
            tailnet_fixture,
        ));
    }
    for l in loops {
        let _ = l.await;
    }
}

/// Resolves once `shutdown` has been triggered (checks the flag too, so a
/// trigger that predates the subscription is not missed).
async fn wait_shutdown(shutdown: &ShutdownToken) {
    let mut rx = shutdown.subscribe();
    if !shutdown.is_triggered() {
        let _ = rx.recv().await;
    }
}

/// Internal accept loop — runs until the shutdown token is triggered, `cut`
/// ends (with its connections), or the listener returns an unrecoverable error.
async fn run_accept_loop(
    listener: TcpListener,
    server: Arc<McpServer>,
    admin: Arc<StatusSource>,
    shutdown: ShutdownToken,
    local_addr: SocketAddr,
    cut: Option<Cut>,
    #[cfg(test)] accepted: Option<tokio::sync::mpsc::UnboundedSender<crate::net_addrs::Accepted>>,
) {
    let ended = cut_off(cut.clone());
    let stop = wait_shutdown(&shutdown);
    tokio::pin!(ended, stop);
    loop {
        tokio::select! {
            biased;
            _ = &mut stop => break,
            _ = &mut ended => break,
            accept_result = listener.accept() => {
                match accept_result {
                    Ok((stream, peer)) => {
                        let srv = Arc::clone(&server);
                        let admin = Arc::clone(&admin);
                        let connection = handle_connection(
                            stream, peer, srv, admin, cut.clone(), shutdown.clone(),
                            #[cfg(test)]
                            accepted.clone(),
                        );
                        if tracing::enabled!(target: "tze_hud_mcp_phases", tracing::Level::DEBUG) {
                            // One HTTP request per connection. The subscriber owns
                            // this process-local ID; it is not a JSON-RPC or agent ID.
                            let span = tracing::debug_span!(
                                target: "tze_hud_mcp_phases",
                                "mcp_request",
                                request_span_id = tracing::field::Empty
                            );
                            if let Some(id) = span.id() {
                                span.record("request_span_id", id.into_u64());
                            }
                            // Enter on each poll, never hold an enter guard across await.
                            tokio::spawn(connection.instrument(span));
                        } else {
                            tokio::spawn(connection);
                        }
                    }
                    Err(e) => {
                        tracing::error!(
                            addr = %local_addr,
                            error = %e,
                            "MCP HTTP: accept error — stopping server"
                        );
                        break;
                    }
                }
            }
        }
    }

    tracing::info!(addr = %local_addr, "MCP HTTP accept loop exited");
}

/// Handle a single HTTP connection: read request, route, write response.
async fn handle_connection(
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
    server: Arc<McpServer>,
    admin: Arc<StatusSource>,
    cut: Option<Cut>,
    shutdown: ShutdownToken,
    #[cfg(test)] accepted: Option<tokio::sync::mpsc::UnboundedSender<crate::net_addrs::Accepted>>,
) {
    #[cfg(test)]
    let on_cut = accepted.map(|accepted| {
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = accepted.send((peer, rx));
        tx
    });
    tokio::select! {
        biased;
        _ = wait_shutdown(&shutdown) => {}
        _ = serve_connection(stream, peer, server, admin, &shutdown) => {}
        _ = cut_off(cut) => {
            #[cfg(test)]
            if let Some(tx) = on_cut {
                let _ = tx.send(());
            }
            tracing::debug!(peer = %peer, "MCP: Remote agents off, connection closed");
        }
    }
}

async fn serve_connection(
    mut stream: tokio::net::TcpStream,
    peer: SocketAddr,
    server: Arc<McpServer>,
    admin: Arc<StatusSource>,
    shutdown: &ShutdownToken,
) {
    use crate::http::{self, OperatorCode, OperatorError, ReadError, Response, Route};
    use tokio::io::AsyncWriteExt;

    let phase_started = tracing::enabled!(target: "tze_hud_mcp_phases", tracing::Level::DEBUG)
        .then(std::time::Instant::now);
    let phase = |phase: &'static str| {
        if let Some(start) = phase_started {
            tracing::debug!(target: "tze_hud_mcp_phases", phase, elapsed_us = start.elapsed().as_micros());
        }
    };
    phase("request_read_begin");
    let request = http::read_request(&mut stream, http::READ_TIMEOUT).await;
    if let Some(started) = &phase_started {
        match &request {
            Ok(_) => phase("request_received"),
            Err(error) => tracing::debug!(
                target: "tze_hud_mcp_phases",
                phase = "request_read_error",
                code = match error {
                    ReadError::Closed => "CLOSED",
                    ReadError::TooLarge => "TOO_LARGE",
                    ReadError::Malformed => "MALFORMED",
                    ReadError::NotImplemented => "NOT_IMPLEMENTED",
                    ReadError::Timeout => "TIMEOUT",
                },
                elapsed_us = started.elapsed().as_micros()
            ),
        }
    }
    let response = match request {
        Ok(req) => match http::route(&req.method, &req.path) {
            Route::Mcp => {
                // Config-gated resident-principal grant; the PSK
                // check still happens independently inside `dispatch`.
                let mut ctx = server.caller_context(req.bearer);
                ctx.session_id = req.session_id;
                let body = std::str::from_utf8(&req.body).unwrap_or("");
                phase("dispatch_begin");
                let result = server.dispatch_session(body, &ctx).await;
                phase("dispatch_complete");
                match result {
                    // MCP: an unknown session is 404, and nothing ran.
                    tze_hud_mcp::server::SessionReply::UnknownSession => Response::not_found(),
                    tze_hud_mcp::server::SessionReply::Body { body, opened } => {
                        let mut response = Response::json(body);
                        response.session_id = opened;
                        response
                    }
                }
            }
            Route::McpEnd => {
                let mut ctx = server.caller_context(req.bearer);
                ctx.session_id = req.session_id;
                match server.end_session(&ctx).await {
                    tze_hud_mcp::server::SessionEnd::Released => Response::accepted(),
                    tze_hud_mcp::server::SessionEnd::Unknown => Response::not_found(),
                    tze_hud_mcp::server::SessionEnd::Unauthenticated => Response::unauthorized(),
                }
            }
            Route::Pair => match &admin.pairing {
                Some(pairing) => pairing.pair(&req.body),
                None => Response::operator_error(
                    403,
                    &OperatorError::new(OperatorCode::PairingClosed, "pairing is not available"),
                ),
            },
            Route::Admin(which) => handle_admin(which, &req, &admin).await,
            Route::Respond(resp) => resp,
        },
        Err(ReadError::Malformed) => Response::bad_request(),
        Err(ReadError::NotImplemented) => Response::not_implemented(),
        Err(e) => {
            tracing::debug!(peer = %peer, error = ?e, "MCP: dropping connection");
            return;
        }
    };

    let bytes = response.to_bytes();
    if let Some(started) = &phase_started {
        tracing::debug!(
            target: "tze_hud_mcp_phases",
            phase = "response_ready",
            status = response.status,
            bytes = bytes.len(),
            elapsed_us = started.elapsed().as_micros()
        );
        phase("response_write_begin");
    }
    // A synchronous portal lock may have blocked this poll through takeover.
    if shutdown.is_triggered() {
        return;
    }
    let written = stream.write_all(&bytes).await;
    if let Some(started) = &phase_started {
        match &written {
            Ok(()) => phase("response_write_complete"),
            Err(error) => tracing::debug!(
                target: "tze_hud_mcp_phases",
                phase = "response_write_error",
                io_kind = ?error.kind(),
                elapsed_us = started.elapsed().as_micros()
            ),
        }
    }
    if let Err(e) = written {
        tracing::debug!(peer = %peer, error = %e, "MCP: write error");
    }
}

/// `POST /admin/update {"channel":...}`: download and verify on a blocking
/// thread, answer, and let the swap and handoff continue in the background.
async fn update_response(
    update: &crate::operator::update::UpdateHandle,
    body: &[u8],
) -> crate::http::Response {
    use crate::http::{OperatorCode, OperatorError, Response};
    use crate::operator::update::{Outcome, UpdateError};
    #[derive(serde::Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Body {
        channel: String,
    }
    let Ok(Body { channel }) = serde_json::from_slice(body) else {
        return Response::operator_error(
            400,
            &OperatorError::new(OperatorCode::UpdateFailed, UpdateError::BadChannel.hint()),
        );
    };
    let handle = update.clone();
    let result = tokio::task::spawn_blocking(move || handle.request(&channel))
        .await
        .unwrap_or(Err(UpdateError::Failed));
    let (status, code) = match result {
        Ok(Outcome::UpToDate) => return Response::json(r#"{"up_to_date":true}"#),
        Ok(Outcome::Started { sha }) => {
            return Response {
                status: 202,
                ..Response::json(serde_json::json!({"updating": true, "sha": sha}).to_string())
            };
        }
        Err(UpdateError::BadChannel) => (400, OperatorCode::UpdateFailed),
        Err(UpdateError::NotInstalled) => (409, OperatorCode::NotInstalled),
        Err(UpdateError::Busy) => (429, OperatorCode::Busy),
        Err(UpdateError::Unavailable) => (503, OperatorCode::Unavailable),
        Err(UpdateError::Failed) => (502, OperatorCode::UpdateFailed),
    };
    let hint = match &result {
        Err(e) => e.hint(),
        Ok(_) => unreachable!("successes returned above"),
    };
    Response::operator_error(status, &OperatorError::new(code, hint))
}

/// Serve an `/admin/*` request. Authentication and the `admin` check come
/// before any admin data is read.
async fn handle_admin(
    which: crate::http::AdminRoute,
    req: &crate::http::Request,
    admin: &StatusSource,
) -> crate::http::Response {
    use crate::http::{
        AdminRoute, OperatorCode, OperatorError, Response, admin_guard, query_param,
    };
    use crate::operator::handoff::RestartError;
    let unavailable = |why: &str| {
        Response::operator_error(503, &OperatorError::new(OperatorCode::Unavailable, why))
    };
    let identity = req
        .bearer
        .as_deref()
        .and_then(|token| admin.agents.load().resolve(token, "").ok());
    if let Err(denied) = admin_guard(identity.as_ref()) {
        return denied;
    }
    match which {
        AdminRoute::Status => {
            let body = if query_param(&req.query, "cost_only") == Some("1") {
                admin.render_cost_only()
            } else {
                admin
                    .render(query_param(&req.query, "cpu") != Some("0"))
                    .await
            };
            Response::json(body.to_string())
        }
        AdminRoute::Screenshot => match &admin.capture {
            None => crate::operator::screenshot::ScreenshotError::Unavailable(
                "this runtime has no display to capture",
            )
            .response(),
            Some(capture) => {
                match query_param(&req.query, "display").map_or(Ok(0), str::parse::<usize>) {
                    Err(_) => Response::bad_request(),
                    Ok(display) => match capture.capture_png(display).await {
                        Ok(png) => Response::png(png),
                        Err(e) => e.response(),
                    },
                }
            }
        },
        AdminRoute::Restart => match &admin.restart {
            None => unavailable("this runtime cannot restart itself"),
            Some(restart) => match restart.request() {
                Ok(()) => Response {
                    status: 202,
                    ..Response::json(r#"{"restarting":true}"#)
                },
                Err(RestartError::Busy) => Response::operator_error(
                    429,
                    &OperatorError::new(OperatorCode::Busy, "a restart is already in progress"),
                ),
                Err(RestartError::Unavailable) => unavailable("could not start the restart"),
            },
        },
        AdminRoute::Update => match &admin.update {
            None => unavailable("this runtime cannot update itself"),
            Some(update) => update_response(update, &req.body).await,
        },
        AdminRoute::Logs => {
            let tail = match query_param(&req.query, "tail") {
                None => 100,
                Some(v) => match v.parse::<usize>() {
                    Ok(n) => n,
                    Err(_) => return Response::bad_request(),
                },
            };
            Response::text(crate::operator::logs::tail(&admin.log_path, tail))
        }
    }
}

// ─── Tests ────────────────────────────────────────────────────────────────────

#[cfg(test)]
mod sibling_tests;

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use tokio::sync::Mutex;
    use tze_hud_scene::graph::SceneGraph;

    pub(super) fn make_scene() -> Arc<Mutex<SceneGraph>> {
        Arc::new(Mutex::new(SceneGraph::new(1920.0, 1080.0)))
    }

    pub(super) fn make_config(port: u16, psk: &str) -> McpServerConfig {
        McpServerConfig {
            startup: None,
            text_fit: None,
            foreground_resolver: None,
            raster_lookup: None,
            appearance: None,
            publication_defaults: Default::default(),
            widget_transition_ms: tze_hud_config::tokens::resolve_motion_duration_ms(
                &Default::default(),
                "motion.state.ms",
            ),
            bind_addrs: vec![format!("127.0.0.1:{port}").parse().unwrap()],
            late_tailnet_port: None,
            agents: tze_hud_scene::config::AgentDirectory::unrestricted(psk).shared(),
            presents: None,
            surfaces: None,
            capture: None,
            restart: None,
            update: None,
            bind_gate: None,
            pairing: None,
        }
    }

    /// Returning from bind is the readiness signal for real loopback requests.
    async fn bind_loopback(psk: &str) -> (ShutdownToken, tokio::task::JoinHandle<()>, SocketAddr) {
        let shutdown = ShutdownToken::new();
        let (handle, addrs) =
            start_mcp_http_server(make_scene(), make_config(0, psk), shutdown.clone(), None)
                .await
                .expect("bind");
        let [addr] = addrs.as_slice() else {
            panic!("expected one ephemeral listener");
        };
        assert!(addr.ip().is_loopback());
        assert_ne!(addr.port(), 0);
        (shutdown, handle, *addr)
    }

    /// Helper: send an HTTP POST to the given addr with a JSON body.
    async fn http_post(addr: SocketAddr, body: &str, bearer: Option<&str>) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpStream;

        let mut conn = TcpStream::connect(addr).await.expect("connect");

        let auth_header = bearer
            .map(|t| format!("Authorization: Bearer {t}\r\n"))
            .unwrap_or_default();

        let request = format!(
            "POST / HTTP/1.0\r\nContent-Type: application/json\r\n{auth_header}Content-Length: {}\r\n\r\n{body}",
            body.len()
        );

        conn.write_all(request.as_bytes()).await.expect("write");

        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.expect("read");
        String::from_utf8_lossy(&resp).into_owned()
    }

    /// Raw request helper for routing tests.
    pub(super) async fn http_raw(addr: SocketAddr, request: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut conn = tokio::net::TcpStream::connect(addr).await.expect("connect");
        conn.write_all(request.as_bytes()).await.expect("write");
        conn.shutdown().await.expect("shutdown writer");
        let mut resp = Vec::new();
        conn.read_to_end(&mut resp).await.expect("read");
        String::from_utf8_lossy(&resp).into_owned()
    }

    #[tokio::test]
    async fn mcp_http_routes_by_method_and_path() {
        let (shutdown, handle, addr) = bind_loopback("k").await;
        let list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let post = |path: &str| {
            format!(
                "POST {path} HTTP/1.1\r\nAuthorization: Bearer k\r\nContent-Length: {}\r\n\r\n{list}",
                list.len()
            )
        };
        for path in ["/", "/mcp"] {
            let r = http_raw(addr, &post(path)).await;
            assert!(r.starts_with("HTTP/1.1 200 "), "{path}: {r}");
            assert!(r.contains("hud_publish"), "{path}: {r}");
        }
        let r = http_raw(addr, "GET / HTTP/1.1\r\n\r\n").await;
        assert!(
            r.starts_with("HTTP/1.1 405 ") && r.contains("Allow: POST, DELETE"),
            "{r}"
        );
        assert!(!r.contains("jsonrpc"));
        let r = http_raw(addr, &post("/nope")).await;
        assert!(r.starts_with("HTTP/1.1 404 "), "{r}");
        assert!(!r.contains("jsonrpc"));
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    /// MCP sessions over HTTP: `initialize` hands back `Mcp-Session-Id`
    /// (body unchanged), calls carry it, `DELETE` releases it, and an
    /// unknown id is a bare 404 before anything runs.
    #[tokio::test]
    async fn mcp_sessions_are_issued_ended_and_refused_over_http() {
        let shutdown = ShutdownToken::new();
        let scene = make_scene();
        let (handle, addrs) = start_mcp_http_server(
            Arc::clone(&scene),
            make_config(0, "k"),
            shutdown.clone(),
            None,
        )
        .await
        .expect("start");
        let addr = addrs[0];
        let request = |method: &str, session: Option<&str>, body: &str| {
            let session = session
                .map(|id| format!("Mcp-Session-Id: {id}\r\n"))
                .unwrap_or_default();
            format!(
                "{method} /mcp HTTP/1.1\r\nAuthorization: Bearer k\r\n{session}Content-Length: {}\r\n\r\n{body}",
                body.len()
            )
        };
        let body_of = |r: &str| r.split_once("\r\n\r\n").unwrap().1.to_owned();
        let init = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"_meta":{"tze-hud/label":"tze-hud\u0007"}}}"#;
        let opened = http_raw(addr, &request("POST", None, init)).await;
        let id = opened
            .lines()
            .find_map(|l| l.strip_prefix("Mcp-Session-Id: "))
            .expect("session header")
            .to_owned();
        let plain = format!(
            r#"{{"jsonrpc":"2.0","id":1,"result":{}}}"#,
            tze_hud_mcp::schema::initialize_result()
        );
        let plain: serde_json::Value = serde_json::from_str(&plain).unwrap();
        let opened_body: serde_json::Value = serde_json::from_str(&body_of(&opened)).unwrap();
        assert_eq!(opened_body, plain, "the initialize body is unchanged");
        let state = r#"{"jsonrpc":"2.0","method":"notifications/tze/session_state","params":{"state":"working"}}"#;
        for session in [None, Some(id.as_str())] {
            let response = http_raw(addr, &request("POST", session, state)).await;
            assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
            assert!(body_of(&response).is_empty());
        }

        let card = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"zone:notification-area","content":{"type":"notification","title":"hi"}}}}"#;
        {
            let mut scene = scene.lock().await;
            scene.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
        }
        let r = http_raw(addr, &request("POST", Some(&id), card)).await;
        assert!(
            r.starts_with("HTTP/1.1 200 ") && !r.contains("isError"),
            "{r}"
        );
        assert!(
            !r.contains("Mcp-Session-Id"),
            "only initialize hands one out"
        );
        let shown = || async {
            scene
                .lock()
                .await
                .zone_registry
                .active_for_zone("notification-area")
                .len()
        };
        assert_eq!(shown().await, 1);

        let r = http_raw(addr, &request("DELETE", Some(&id), "")).await;
        assert!(r.starts_with("HTTP/1.1 202 "), "{r}");
        assert_eq!(shown().await, 0, "ending the session released its card");
        for method in ["POST", "DELETE"] {
            let r = http_raw(addr, &request(method, Some(&id), card)).await;
            assert!(r.starts_with("HTTP/1.1 404 "), "{method}: {r}");
            assert!(!r.contains("jsonrpc"));
        }
        assert_eq!(shown().await, 0, "a 404 had no effect");
        assert!(
            http_raw(addr, &request("POST", Some(&id), state))
                .await
                .starts_with("HTTP/1.1 404 ")
        );
        let r = http_raw(addr, "DELETE /mcp HTTP/1.1\r\nMcp-Session-Id: x\r\n\r\n").await;
        assert!(r.starts_with("HTTP/1.1 401 "), "{r}");
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    fn admin_agents() -> SharedAgents {
        let mut dir = tze_hud_scene::config::AgentDirectory::default();
        let perms = |p: &[&str]| p.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        dir.insert(
            "root",
            tze_hud_scene::config::hash_psk("root-psk"),
            perms(&["*", "operator_admin"]),
        );
        dir.insert(
            "star",
            tze_hud_scene::config::hash_psk("star-psk"),
            perms(&["*"]),
        );
        dir.shared()
    }

    fn admin_source() -> (tempfile::TempDir, StatusSource) {
        let logs = tempfile::tempdir().unwrap();
        let src = StatusSource {
            sessions: None,
            scene: None,
            portals: None,
            startup: None,
            appearance: None,
            agents: admin_agents(),
            binds: Arc::new(std::sync::Mutex::new(vec![
                "127.0.0.1:9090".parse().unwrap(),
            ])),
            safe_mode: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            presents: None,
            surfaces: None,
            capture: None,
            restart: None,
            update: None,
            pairing: None,
            firewall: Arc::new(crate::firewall::FirewallProbe::new(|| {
                crate::firewall::TailnetInbound::Blocked {
                    reason: crate::firewall::BlockReason::NoAllowRule,
                    rule: None,
                }
            })),
            log_path: logs.path().join("hud.log"),
        };
        (logs, src)
    }

    fn admin_get(path_and_query: &str, bearer: Option<&str>) -> crate::http::Request {
        let (path, query) = path_and_query
            .split_once('?')
            .unwrap_or((path_and_query, ""));
        crate::http::Request {
            method: "GET".into(),
            path: path.into(),
            query: query.into(),
            bearer: bearer.map(str::to_owned),
            session_id: None,
            body: Vec::new(),
        }
    }

    #[tokio::test(start_paused = true)]
    async fn admin_requires_the_admin_entry_not_just_star() {
        use crate::http::AdminRoute::{Logs, Status};
        let (_logs, src) = admin_source();
        for (bearer, status) in [
            (None, 401),
            (Some("wrong"), 401),
            (Some("star-psk"), 403),
            (Some("root-psk"), 200),
        ] {
            for which in [Status, Logs] {
                let req = admin_get("/admin/x", bearer);
                let r = handle_admin(which, &req, &src).await;
                assert_eq!(r.status, status, "{bearer:?} {which:?}");
                if status == 403 {
                    assert!(String::from_utf8_lossy(&r.body).contains("NOT_ADMIN"));
                }
                if status == 200 && matches!(which, Status) {
                    let body: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
                    assert!(body["portals"].is_null());
                    assert!(body["notifications"].is_null());
                    assert!(body["widgets"].is_null());
                    assert_eq!(body["link_launches"], 0);
                }
            }
        }

        // Admin requests resolve the current directory too: neither a stale
        // key nor a formerly granted admin permission survives a reload.
        for permissions in [vec!["*", "operator_admin"], vec!["*"], vec![]] {
            let mut changed = tze_hud_scene::config::AgentDirectory::default();
            changed.insert(
                "star",
                tze_hud_scene::config::hash_psk("star-psk"),
                vec!["*".to_string()],
            );
            if !permissions.is_empty() {
                changed.insert(
                    "root",
                    tze_hud_scene::config::hash_psk("rotated-root-psk"),
                    permissions.iter().map(|p| p.to_string()).collect(),
                );
            }
            src.agents.store(Arc::new(changed));
            let expected = if permissions.contains(&"operator_admin") {
                200
            } else if permissions.is_empty() {
                401
            } else {
                403
            };
            for which in [Status, Logs] {
                for (bearer, status) in [
                    ("root-psk", 401),
                    ("rotated-root-psk", expected),
                    ("star-psk", 403),
                ] {
                    let req = admin_get("/admin/x", Some(bearer));
                    let r = handle_admin(which, &req, &src).await;
                    assert_eq!(r.status, status, "{bearer} {permissions:?} {which:?}");
                    if status == 403 {
                        assert!(String::from_utf8_lossy(&r.body).contains("NOT_ADMIN"));
                    }
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn admin_status_names_the_open_panel_display() {
        let (_logs, mut src) = admin_source();
        let ui = crate::operator::surface_status::UiHandle::default();
        src.surfaces = Some(crate::operator::surface_status::probe(
            Arc::new(Mutex::new(SceneGraph::new(1280.0, 720.0))),
            Arc::clone(&ui),
            Default::default(),
        ));
        let request = admin_get("/admin/status", Some("root-psk"));
        for display in [None, Some("DISPLAY3"), None] {
            ui.lock().unwrap().panel_display = display.map(str::to_owned);
            let response = handle_admin(crate::http::AdminRoute::Status, &request, &src).await;
            assert_eq!(response.status, 200);
            let status: serde_json::Value = serde_json::from_slice(&response.body).unwrap();
            assert_eq!(
                status.get("panel_display"),
                Some(&serde_json::json!(display))
            );
        }
    }

    #[tokio::test]
    async fn admin_screenshot_is_guarded_then_served_as_png() {
        use crate::http::AdminRoute::Screenshot;
        let (_logs, mut src) = admin_source();
        let (signal, mut wake) = tokio::sync::mpsc::unbounded_channel();
        let (endpoint, inbox) =
            crate::operator::screenshot::capture_channel(move || signal.send(()).unwrap());
        src.capture = Some(endpoint);
        async fn get(src: &StatusSource, bearer: Option<&str>) -> crate::http::Response {
            let req = admin_get("/admin/screenshot", bearer);
            handle_admin(Screenshot, &req, src).await
        }
        // The guard runs before any capture is requested.
        assert_eq!(get(&src, None).await.status, 401);
        assert_eq!(get(&src, Some("star-psk")).await.status, 403);
        assert!(wake.try_recv().is_err(), "unauthorized capture requested");
        // Serve the actual compositor wake. A missed wake makes the endpoint
        // time out and complete first, instead of leaving a polling thread.
        let ok = {
            let request = get(&src, Some("root-psk"));
            tokio::pin!(request);
            tokio::select! {
                Some(()) = wake.recv() => {},
                early = &mut request => panic!("capture finished before wake: {}", early.status),
            }
            let capture = inbox.next_live().expect("one live capture on wake");
            capture
                .reply
                .send(Ok(tze_hud_compositor::CapturedFrame {
                    width: 1,
                    height: 1,
                    rgba: vec![1, 2, 3, 4],
                }))
                .expect("request still live");
            request.await
        };
        assert!(wake.try_recv().is_err(), "duplicate capture requested");
        assert_eq!((ok.status, ok.content_type), (200, "image/png"));
        assert_eq!(&ok.body[..4], b"\x89PNG");
        // No capture endpoint (headless runtime): 503, not a hang.
        src.capture = None;
        assert_eq!(get(&src, Some("root-psk")).await.status, 503);
    }

    #[tokio::test]
    async fn admin_restart_is_guarded_single_flight_and_ignores_the_body() {
        use crate::http::AdminRoute::Restart;
        use crate::operator::handoff::RestartHandle;
        let (_logs, mut src) = admin_source();
        let post = |bearer: Option<&str>| {
            let mut req = admin_get("/admin/restart", bearer);
            req.method = "POST".into();
            // Nothing in a request can steer the relaunch.
            req.body = br#"{"args":["--evil"],"exe":"x"}"#.to_vec();
            req
        };
        // No relaunch configured (headless): 503, after the guard.
        assert_eq!(handle_admin(Restart, &post(None), &src).await.status, 401);
        assert_eq!(
            handle_admin(Restart, &post(Some("star-psk")), &src)
                .await
                .status,
            403
        );
        assert_eq!(
            handle_admin(Restart, &post(Some("root-psk")), &src)
                .await
                .status,
            503
        );

        // Hold the first launch in flight until the conflicting request has
        // returned. Slow scheduling cannot make the busy window disappear.
        let (started, attempts) = std::sync::mpsc::channel();
        let (release, wait) = std::sync::mpsc::channel();
        let wait = std::sync::Mutex::new(wait);
        src.restart = Some(RestartHandle::with_spawner(
            Box::new(move |_| {
                started.send(()).unwrap();
                wait.lock().unwrap().recv().unwrap();
                Err(std::io::Error::other("end controlled restart"))
            }),
            Arc::new(|| {}),
            std::time::Duration::from_millis(300),
            crate::operator::handoff::Busy::default(),
        ));
        let first = handle_admin(Restart, &post(Some("root-psk")), &src).await;
        assert_eq!(first.status, 202);
        assert_eq!(first.body, br#"{"restarting":true}"#);
        attempts
            .recv_timeout(std::time::Duration::from_secs(5))
            .expect("no relaunch attempted");
        let second = handle_admin(Restart, &post(Some("root-psk")), &src).await;
        assert_eq!(second.status, 429);
        assert!(String::from_utf8_lossy(&second.body).contains("BUSY"));
        release.send(()).unwrap();
        // Dropping the outer handle leaves the sender owned by the worker.
        // Disconnection proves completion with no second launch queued.
        drop(src.restart.take());
        assert_eq!(
            attempts.recv_timeout(std::time::Duration::from_secs(5)),
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected)
        );
    }

    #[tokio::test]
    async fn admin_update_is_guarded_and_answers_constant_errors() {
        use crate::http::AdminRoute::Update;
        use crate::operator::install::InstallPaths;
        use crate::operator::update::{UpdateConfig, UpdateHandle};
        let (root, mut src) = admin_source();
        let post = |bearer: Option<&str>, body: &str| {
            let mut req = admin_get("/admin/update", bearer);
            req.method = "POST".into();
            req.body = body.as_bytes().to_vec();
            req
        };
        let ok = r#"{"channel":"dev"}"#;
        assert_eq!(
            handle_admin(Update, &post(None, ok), &src).await.status,
            401
        );
        assert_eq!(
            handle_admin(Update, &post(Some("star-psk"), ok), &src)
                .await
                .status,
            403
        );
        // Guarded first, then 503 without an updater (headless).
        assert_eq!(
            handle_admin(Update, &post(Some("root-psk"), ok), &src)
                .await
                .status,
            503
        );

        let root = root.path();
        let paths = InstallPaths::from_dirs(&root.join("Local"), &root.join("Roaming"));
        // Fail the downloader before any network access. The updater may
        // discard staged files, so its install directory must be private.
        let cfg = UpdateConfig {
            base_url: "https://example.invalid/releases".into(),
            curl: root.join("missing-curl"),
            fetch_timeout: std::time::Duration::from_secs(2),
        };
        let handle = |exe: &std::path::Path| {
            UpdateHandle::with_parts(
                cfg.clone(),
                crate::operator::update::PUBLIC_KEY.to_owned(),
                paths.clone(),
                exe.to_path_buf(),
                "old".into(),
                "dev-old".into(),
                Box::new(|_| unreachable!("no handoff without a verified release")),
                Arc::new(|| {}),
                std::time::Duration::from_millis(50),
                Box::new(|_| {}),
                crate::operator::handoff::Busy::default(),
            )
        };
        let body_of = |r: &crate::http::Response| String::from_utf8_lossy(&r.body).into_owned();

        src.update = Some(handle(&paths.exe));
        for bad in [
            "",
            "{}",
            r#"{"channel":"main"}"#,
            r#"{"channel":"dev","url":"x"}"#,
        ] {
            let r = handle_admin(Update, &post(Some("root-psk"), bad), &src).await;
            assert_eq!(r.status, 400, "{bad:?}");
        }
        let failed = handle_admin(Update, &post(Some("root-psk"), ok), &src).await;
        assert_eq!(failed.status, 502);
        assert!(body_of(&failed).contains("UPDATE_FAILED"));
        // Every failure cause reads the same on the wire.
        let again = handle_admin(
            Update,
            &post(Some("root-psk"), r#"{"channel":"v1.2.3"}"#),
            &src,
        )
        .await;
        assert_eq!(again.status, 502);
        assert_eq!(failed.body, again.body);

        src.update = Some(handle(&root.join("elsewhere").join("tze_hud.exe")));
        let outside = handle_admin(Update, &post(Some("root-psk"), ok), &src).await;
        assert_eq!(outside.status, 409);
        assert!(body_of(&outside).contains("NOT_INSTALLED"));
    }

    /// `/admin/status` lists each live MCP session with its label and how
    /// much it holds, so a leaked session is visible.
    #[tokio::test]
    async fn admin_status_lists_live_sessions() {
        let (_logs, mut src) = admin_source();
        let scopes = Arc::new(tze_hud_mcp::scopes::Scopes::default());
        let (busy, _) = scopes.open("claude", Some("tze-hud"), |_| true);
        scopes.open("claude", Some("tze-hud"), |_| true);
        let mut scene = SceneGraph::new(1920.0, 1080.0);
        scene.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
        scene
            .publish_to_zone(
                "subtitle",
                tze_hud_scene::types::ZoneContent::StreamText("hi".into()),
                &busy.namespace,
                None,
                None,
                None,
            )
            .unwrap();
        src.scene = Some(Arc::new(Mutex::new(scene)));
        src.sessions = Some(scopes);
        let r = handle_admin(
            crate::http::AdminRoute::Status,
            &admin_get("/admin/status?cpu=0", Some("root-psk")),
            &src,
        )
        .await;
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        let sessions = v["sessions"].as_array().unwrap();
        assert_eq!(sessions.len(), 2);
        for (session, label, holdings) in [
            (&sessions[0], "tze-hud", 1),
            (&sessions[1], "tze-hud (2)", 0),
        ] {
            assert_eq!(session["agent"], "claude");
            assert_eq!(session["label"], label);
            assert_eq!(session["holdings"], holdings);
            assert!(session["last_call_ms"].as_u64().unwrap() > 0);
            assert!(session["state"].is_null());
            assert!(session["reason"].is_null());
            assert!(session["since_ms"].is_null());
        }
    }

    /// `?cpu=0` answers without the CPU sample window, for polling harnesses.
    #[tokio::test(start_paused = true)]
    async fn admin_status_cpu_0_skips_the_sample() {
        let (_logs, src) = admin_source();
        for (query, sampled) in [("/admin/status", true), ("/admin/status?cpu=0", false)] {
            let started = tokio::time::Instant::now();
            let r = handle_admin(
                crate::http::AdminRoute::Status,
                &admin_get(query, Some("root-psk")),
                &src,
            )
            .await;
            let waited = started.elapsed();
            let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
            assert_eq!(
                waited >= crate::operator::status::CPU_SAMPLE,
                sampled,
                "{query}"
            );
            if !sampled {
                assert!(v["cpu_pct_2s"].is_null(), "{query}");
                assert!(v.get("idle_since_ms").is_some() && v.get("portals").is_some());
            }
        }
    }

    /// R5.1: `?cost_only=1` requires admin, skips the 2s sleep, skips
    /// `WINDOW_STATE_PROBE`, skips scene/hub locks, and does not wake or present.
    #[allow(clippy::await_holding_lock)] // Intentionally holds hub lock to prove ?cost_only=1 never touches it.
    #[tokio::test(start_paused = true)]
    async fn admin_status_cost_only_is_non_waking_and_skips_probes() {
        let (_logs, mut src) = admin_source();
        let scene = Arc::new(Mutex::new(SceneGraph::new(1920.0, 1080.0)));
        let portals = tze_hud_mcp::PortalHandle::new(
            tze_hud_portal::PortalHub::new(Default::default()),
            Arc::new(tze_hud_scene::clock::TestClock::new(1_000)),
        );
        let counters = Arc::new(crate::idle_efficiency::IdleEfficiencyCounters::default());
        counters.record_present();
        counters.record_display_present("PRIMARY");
        src.scene = Some(Arc::clone(&scene));
        src.portals = Some(portals.clone());
        src.presents = Some(Arc::clone(&counters));
        // Non-admin and unauthenticated are rejected.
        assert_eq!(
            handle_admin(
                crate::http::AdminRoute::Status,
                &admin_get("/admin/status?cost_only=1", Some("star-psk")),
                &src,
            )
            .await
            .status,
            403
        );
        assert_eq!(
            handle_admin(
                crate::http::AdminRoute::Status,
                &admin_get("/admin/status?cost_only=1", None),
                &src,
            )
            .await
            .status,
            401
        );

        // Hold both scene and portal hub locks AND install a probe that must not run
        // on this test thread (scoped by thread id so parallel tests cannot race it).
        struct ClearProbe;
        impl Drop for ClearProbe {
            fn drop(&mut self) {
                crate::operator::status::clear_window_state_probe();
            }
        }
        let this_thread = std::thread::current().id();
        let probe_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let probe_flag = Arc::clone(&probe_calls);
        crate::operator::status::set_window_state_probe(Arc::new(move || {
            if std::thread::current().id() == this_thread {
                probe_flag.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            }
            Default::default()
        }));
        let _clear_probe = ClearProbe;
        let _scene_guard = scene.lock().await;
        let _hub_guard = portals.hub.lock().unwrap();
        let before = counters.snapshot();
        let idle_before = counters.idle_since_ms();

        let started = tokio::time::Instant::now();
        let r0 = handle_admin(
            crate::http::AdminRoute::Status,
            &admin_get("/admin/status?cost_only=1", Some("root-psk")),
            &src,
        )
        .await;
        let waited = started.elapsed();
        assert_eq!(r0.status, 200);
        assert_eq!(waited, std::time::Duration::ZERO);
        assert_eq!(probe_calls.load(std::sync::atomic::Ordering::SeqCst), 0);
        assert_eq!(counters.snapshot(), before);
        assert!(counters.idle_since_ms() >= idle_before);

        let v0: serde_json::Value = serde_json::from_slice(&r0.body).unwrap();
        let keys: std::collections::BTreeSet<&str> =
            v0.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(
            keys,
            std::collections::BTreeSet::from(["cost", "pid", "sha", "uptime_s", "version"])
        );
        let c0 = &v0["cost"];
        assert!(c0["sample_monotonic_us"].is_u64());
        assert_eq!(c0["presents"]["total"], 1);
        assert_eq!(c0["presents"]["by_display"]["PRIMARY"], 1);
        assert!(c0["publish_to_present_ms"].is_null());
        #[cfg(target_os = "linux")]
        {
            assert!(c0["cpu_us"].is_u64());
            assert!(c0["working_set_bytes"].as_u64().unwrap() > 0);
            assert!(c0["threads"].as_u64().unwrap() >= 1);
            assert!(c0["gpu_local_bytes"].is_null());
            assert!(c0["timer_resolution_us"].is_null());
            assert_eq!(c0["fine_timer_active"], false);
        }

        // Second snapshot is monotonic.
        let r1 = handle_admin(
            crate::http::AdminRoute::Status,
            &admin_get("/admin/status?cost_only=1", Some("root-psk")),
            &src,
        )
        .await;
        let v1: serde_json::Value = serde_json::from_slice(&r1.body).unwrap();
        assert!(
            v1["cost"]["sample_monotonic_us"].as_u64().unwrap()
                >= c0["sample_monotonic_us"].as_u64().unwrap()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn admin_status_has_every_key_and_no_secrets() {
        let raw_legacy = r"  \\.\dIsPlAy6  ";
        let mut harness = crate::windowed::HeadlessEventLoopHarness::new();
        harness.publish_display_fixture(
            std::collections::HashMap::from([
                ("subtitle".into(), raw_legacy.into()),
                ("pip".into(), "DEL41A2-MISSING".into()),
            ]),
            &["PRIMARY", "DISPLAY6"],
        );
        let (_logs, src) = admin_source();
        let r = handle_admin(
            crate::http::AdminRoute::Status,
            &admin_get("/admin/status", Some("root-psk")),
            &src,
        )
        .await;
        let text = String::from_utf8(r.body).unwrap();
        for credential in ["root-psk", "star-psk"] {
            assert!(!text.contains(credential), "{text}");
            assert!(
                !text.contains(
                    &serde_json::to_string(&tze_hud_scene::config::hash_psk(credential)).unwrap()
                ),
                "{text}"
            );
        }
        let v: serde_json::Value = serde_json::from_str(&text).unwrap();
        for key in [
            "version",
            "sha",
            "channel",
            "pid",
            "uptime_s",
            "binds",
            "remote_agents",
            "tailnet_inbound",
            "agents",
            "safe_mode",
            "frames_presented",
            "idle_since_ms",
            "portals",
            "cpu_pct_2s",
            "cpu_pct_avg",
            "last_update",
            "last_restart",
            "config_reload",
            "os_prefs",
            "cost",
        ] {
            assert!(v.get(key).is_some(), "missing {key}: {text}");
        }
        let cost = &v["cost"];
        for key in [
            "sample_monotonic_us",
            "cpu_us",
            "working_set_bytes",
            "private_bytes",
            "gpu_local_bytes",
            "threads",
            "fine_timer_active",
            "timer_resolution_us",
            "wakeups",
            "presents",
            "gpu_submissions",
            "surface_acquisitions",
            "publish_to_present_ms",
        ] {
            assert!(cost.get(key).is_some(), "missing cost.{key}: {text}");
        }
        assert_eq!(
            v["agents"],
            serde_json::json!([{"id":"root","admin":true},{"id":"star","admin":false}])
        );
        assert_eq!(v["binds"], serde_json::json!(["127.0.0.1:9090"]));
        assert_eq!(v["tailnet_inbound"]["state"], "blocked");
        assert_eq!(v["tailnet_inbound"]["reason"], "no_allow_rule");
        assert!(v["tailnet_inbound"]["fix"].is_string(), "{text}");
        assert_eq!(v["displays"][0]["key"], "PRIMARY");
        assert_eq!(v["displays"][0]["zones"], serde_json::json!([]));
        assert_eq!(
            v["unplaced_zones"],
            serde_json::json!([
                {"zone":"pip", "display":"DEL41A2-MISSING", "reason":"not_connected"},
                {"zone":"subtitle", "display":raw_legacy, "reason":"legacy_key"},
            ])
        );
        // The observation remains admin-only, even with legacy config present.
        let denied = handle_admin(
            crate::http::AdminRoute::Status,
            &admin_get("/admin/status", Some("star-psk")),
            &src,
        )
        .await;
        assert_eq!(denied.status, 403);
        // Observe real publication/cleanup owners without renewing or sweeping.
        use crate::operator::diagnostics::{self, StartupDiagnostics};
        use tze_hud_portal::{PortalHub, PortalKey, PortalLimits, Publish};
        use tze_hud_scene::clock::{Clock, TestClock};
        use tze_hud_scene::{Publication, Publisher, Rect, SceneId, ZoneContent};
        let clock = Arc::new(TestClock::new(1_000));
        let mut graph = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
        let raw = toml::from_str(
            r#"
            [[tabs]]
            name = "Main"
            [[tabs.widgets]]
            widget_type = "gauge"
            instance_id = "diagnostic-gauge"
        "#,
        )
        .unwrap();
        let boot = crate::scene_startup::run_scene_startup(
            &raw,
            None,
            &mut graph,
            tze_hud_config::tokens::OsPreferences::default(),
        )
        .unwrap();
        let startup = StartupDiagnostics::new(boot.startup_warnings);
        let pending = diagnostics::render(None, None, Some(&startup));
        assert_eq!(pending.0["state"], "unavailable");
        assert_eq!(pending.1["state"], "pending");
        startup.finish_fonts(Default::default());
        let complete = diagnostics::render(None, None, Some(&startup));
        assert_eq!(complete.1["state"], "complete");
        assert_eq!(complete.1["items"], serde_json::json!([]));
        let private = "synthetic-private-content-params-and-transcript";
        graph
            .publish_to_zone(
                "subtitle",
                ZoneContent::StreamText(private.into()),
                "removed-agent",
                Some("synthetic-private-key".into()),
                Some(clock.now_us() + 1_501),
                None,
            )
            .unwrap();
        let lease = graph.grant_lease("tile-owner", 100);
        let tab = graph.active_tab.unwrap();
        let tile = graph
            .create_tile(
                tab,
                "tile-owner",
                lease,
                Rect::new(0.0, 0.0, 100.0, 100.0),
                0,
            )
            .unwrap();
        let backing = graph
            .create_tile(
                tab,
                "tze_hud_portal_driver",
                lease,
                Rect::new(0.0, 0.0, 100.0, 100.0),
                1,
            )
            .unwrap();
        let zone_backing = graph
            .create_tile(
                tab,
                "runtime-zone",
                lease,
                Rect::new(0.0, 0.0, 100.0, 100.0),
                0,
            )
            .unwrap();
        graph.tiles.get_mut(&zone_backing).unwrap().z_order = tze_hud_scene::types::ZONE_TILE_Z_MIN;
        let portals =
            tze_hud_mcp::PortalHandle::new(PortalHub::new(PortalLimits::default()), clock.clone());
        let key = PortalKey::new("portal-owner", "reading");
        portals
            .hub
            .lock()
            .unwrap()
            .publish_with_hold(
                &key,
                Publish {
                    text: Some(private.into()),
                    ..Default::default()
                },
                Some(0),
                clock.now_us(),
            )
            .unwrap();
        let scene = Arc::new(Mutex::new(graph));
        let snapshot = || diagnostics::render(Some(&scene), Some(&portals), Some(&startup));
        let rows = |value: &serde_json::Value| -> Vec<serde_json::Value> {
            value["agents"]
                .as_array()
                .unwrap()
                .iter()
                .flat_map(|agent| agent["surfaces"].as_array().unwrap().iter().cloned())
                .collect()
        };
        let before = serde_json::to_value(&*scene.lock().await).unwrap();
        let (observed, warnings) = snapshot();
        assert_eq!(observed["state"], "complete");
        assert_eq!(warnings["state"], "complete");
        assert_eq!(rows(&observed).len(), 3);
        let find = |value: &serde_json::Value, surface: &str| {
            rows(value)
                .into_iter()
                .find(|row| row["surface"] == surface)
                .unwrap()
        };
        assert_eq!(find(&observed, "zone:subtitle")["expires_in_ms"], 2);
        assert_eq!(
            find(&observed, &format!("tile:{tile}"))["expiry_kind"],
            "lease"
        );
        assert_eq!(
            find(&observed, "portal:reading")["expiry_kind"],
            "until_clear"
        );
        assert!(!observed.to_string().contains(&backing.to_string()));
        assert!(!observed.to_string().contains("runtime-zone"));
        assert!(!observed.to_string().contains(private));
        assert!(!observed.to_string().contains("synthetic-private-key"));
        assert_eq!(snapshot().0, observed);
        assert_eq!(serde_json::to_value(&*scene.lock().await).unwrap(), before);
        assert_eq!(
            portals
                .hub
                .lock()
                .unwrap()
                .get(&key)
                .unwrap()
                .unread_output_count(),
            1
        );
        let scene_guard = scene.lock().await;
        assert_eq!(snapshot().0["sources"]["scene"], "busy");
        let hub_guard = portals.hub.lock().unwrap();
        let busy = snapshot().0;
        assert_eq!(busy["state"], "unavailable");
        assert!(busy["omitted_records"].is_null());
        drop(hub_guard);
        drop(scene_guard);
        clock.advance_us(1_501);
        let due = find(&snapshot().0, "zone:subtitle");
        assert_eq!(due["phase"], "cleanup_due");
        assert_eq!(due["expires_in_ms"], 0);
        scene.lock().await.drain_expired_zone_publications();
        assert!(
            !rows(&snapshot().0)
                .iter()
                .any(|row| row["surface"] == "zone:subtitle")
        );
        // The normal lease transition, not a synthetic observer timeout, bounds tiles.
        scene
            .lock()
            .await
            .suspend_lease(&lease, clock.now_millis())
            .unwrap();
        let suspended = find(&snapshot().0, &format!("tile:{tile}"));
        assert_eq!(suspended["phase"], "suspended");
        assert_eq!(suspended["expiry_kind"], "suspension_limit");
        assert_eq!(
            suspended["expires_in_ms"],
            SceneGraph::DEFAULT_MAX_SUSPENSION_MS
        );
        // Degradation overrides an indefinite hold, including paused liveness.
        portals.hub.lock().unwrap().degrade(&key, clock.now_us());
        portals.hub.lock().unwrap().suspend_liveness(clock.now_us());
        assert_eq!(
            find(&snapshot().0, "portal:reading")["expiry_kind"],
            "idle_reclaim"
        );
        clock.advance(30_000);
        assert_eq!(
            find(&snapshot().0, "portal:reading")["phase"],
            "cleanup_due"
        );
        portals.hub.lock().unwrap().sweep(clock.now_us());
        assert!(
            !rows(&snapshot().0)
                .iter()
                .any(|row| row["kind"] == "portal")
        );
        portals
            .hub
            .lock()
            .unwrap()
            .publish(&key, Publish::default(), clock.now_us())
            .unwrap();
        assert_eq!(
            find(&snapshot().0, "portal:reading")["expiry_kind"],
            "activity"
        );
        // Relative widget lifetimes begin on actual application, and pause with
        // widgets; an absolute deadline cannot hide an earlier auto-clear.
        {
            let mut s = scene.lock().await;
            s.set_widget_auto_clear("diagnostic-gauge", Some(1_000));
            s.schedule_publication(
                clock.now_us() + 1_000,
                Publisher::namespace("scheduled-owner"),
                Publication::Widget {
                    widget_name: "diagnostic-gauge".into(),
                    params: Default::default(),
                    merge_key: None,
                    transition_ms: 0,
                    ttl_us: Some(5_000_000),
                    expires_at_wall_us: Some(clock.now_us() + 3_600_000_000),
                },
            );
        }
        let pending = find(&snapshot().0, "widget:diagnostic-gauge");
        assert_eq!(pending["phase"], "scheduled");
        assert_eq!(pending["expiry_kind"], "unknown");
        assert!(pending["expires_in_ms"].is_null());
        clock.advance(10_000);
        let applied = scene.lock().await.apply_due_publications();
        assert!(applied[0].result.is_ok(), "{:?}", applied[0]);
        assert_eq!(
            find(&snapshot().0, "widget:diagnostic-gauge")["expires_in_ms"],
            1_000
        );
        scene.lock().await.pause_widget_ttls();
        clock.advance(10_000);
        assert_eq!(scene.lock().await.drain_expired_widget_publications(), 0);
        let paused = find(&snapshot().0, "widget:diagnostic-gauge");
        assert_eq!(paused["phase"], "suspended");
        assert_eq!(paused["expiry_kind"], "unknown");
        scene.lock().await.resume_widget_ttls();
        clock.advance(1_000);
        assert_eq!(
            find(&snapshot().0, "widget:diagnostic-gauge")["phase"],
            "cleanup_due"
        );
        assert_eq!(scene.lock().await.drain_expired_widget_publications(), 1);
        // Lease TTL, orphan grace and private preclaim origin use the same
        // production transitions as cleanup, including the TTL=0 discrepancy.
        {
            clock.set_us(clock.now_us().div_ceil(1000) * 1000);
            let mut s = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
            s.zone_registry = tze_hud_scene::ZoneRegistry::with_defaults();
            let tab = s.create_tab("lifetimes", 0).unwrap();
            let lease = s.grant_lease("leased", 40);
            s.publish_to_zone_for_lease(
                "subtitle",
                ZoneContent::StreamText(private.into()),
                "leased",
                None,
                Some(clock.now_us() + 40_000),
                None,
                vec![],
                Some(lease),
            )
            .unwrap();
            let expired = s.grant_lease("zero-ttl", 0);
            let id = s
                .create_tile(tab, "zero-ttl", expired, Rect::new(0.0, 0.0, 10.0, 10.0), 0)
                .unwrap();
            let mut values = Vec::new();
            s.visit_holdings(|row| {
                values.push((
                    row.kind.to_owned(),
                    row.id.to_owned(),
                    row.phase.to_owned(),
                    row.expiry_kind.to_owned(),
                    row.deadline_wall_us,
                ))
            });
            assert!(
                values
                    .iter()
                    .any(|row| row.1 == id.to_string() && row.2 == "cleanup_due")
            );
            assert!(
                values
                    .iter()
                    .any(|row| row.0 == "zone" && row.3 == "content")
            ); // tie wins content
            s.disconnect_lease(&lease, clock.now_millis()).unwrap();
            s.leases.get_mut(&lease).unwrap().grace_period_ms = 2;
            values.clear();
            s.visit_holdings(|row| {
                values.push((
                    row.kind.to_owned(),
                    row.id.to_owned(),
                    row.phase.to_owned(),
                    row.expiry_kind.to_owned(),
                    row.deadline_wall_us,
                ))
            });
            assert!(
                values
                    .iter()
                    .any(|row| row.0 == "zone" && row.2 == "orphaned" && row.3 == "orphan_grace")
            );
            clock.advance(2);
            s.expire_leases();
            assert!(s.zone_registry.active_publishes.values().all(Vec::is_empty));
            let origin = SceneId::new();
            s.schedule_publication(
                clock.now_us(),
                Publisher {
                    origin: Some(origin),
                    ..Publisher::namespace("preclaim")
                },
                Publication::Zone {
                    zone_name: "notification-area".into(),
                    content: ZoneContent::Notification(tze_hud_scene::NotificationPayload {
                        text: private.into(),
                        ..Default::default()
                    }),
                    merge_key: None,
                    expires_at_wall_us: None,
                    content_classification: None,
                    breakpoints: vec![],
                    held: false,
                    answer_window: false,
                },
            );
            let mut pending = Vec::new();
            s.visit_holdings(|row| {
                pending.push((
                    row.phase.to_owned(),
                    row.expiry_kind.to_owned(),
                    row.deadline_wall_us,
                ))
            });
            assert_eq!(pending, vec![("scheduled".into(), "unknown".into(), None)]);
            assert!(s.apply_due_publications()[0].result.is_ok());
            assert!(s.orphan_publications(origin, clock.now_millis(), 1));
            let shared = Arc::new(Mutex::new(s));
            let observed = diagnostics::render(Some(&shared), None, None).0;
            assert_eq!(
                find(&observed, "zone:notification-area")["expiry_kind"],
                "orphan_grace"
            );
            assert_eq!(
                find(&observed, "zone:notification-area")["expires_in_ms"],
                1
            );
            clock.advance(1);
            assert_eq!(
                find(
                    &diagnostics::render(Some(&shared), None, None).0,
                    "zone:notification-area"
                )["phase"],
                "cleanup_due"
            );
            shared.lock().await.expire_leases();
            assert!(rows(&diagnostics::render(Some(&shared), None, None).0).is_empty());
        }
        // Exercise global bounds through authoritative accepted records, retaining
        // exact record counts and whole identifiers under escaping-heavy bytes.
        {
            let mut s = scene.lock().await;
            let template = s.zone_registry.zones["subtitle"].clone();
            for n in 0..300 {
                let mut zone = template.clone();
                zone.name = format!("{n:03}{}", "\"".repeat(80));
                let name = zone.name.clone();
                s.register_zone(zone);
                s.publish_to_zone(
                    &name,
                    ZoneContent::StreamText(private.into()),
                    "bounded-owner",
                    None,
                    None,
                    None,
                )
                .unwrap();
            }
        }
        let bounded = snapshot().0;
        assert_eq!(bounded["state"], "partial");
        assert!(serde_json::to_vec(&bounded).unwrap().len() <= 49_152);
        let represented: u64 = rows(&bounded)
            .iter()
            .map(|row| row["count"].as_u64().unwrap())
            .sum();
        assert_eq!(
            represented + bounded["omitted_records"].as_u64().unwrap(),
            302
        );
        assert_eq!(bounded["omitted_agents"], 2); // portal/tile sort after bounded-owner
        assert!(rows(&bounded).len() <= 256);
        assert!(!bounded.to_string().contains(private));
        // Separate owner cardinality, exact aggregate counts and whole-ID
        // omissions from the byte case above. Only identical deadlines coalesce.
        {
            let mut s = SceneGraph::new_with_clock(1920.0, 1080.0, clock.clone());
            s.zone_registry = tze_hud_scene::ZoneRegistry::with_defaults();
            let template = s.zone_registry.zones["subtitle"].clone();
            for n in 0..65 {
                let mut zone = template.clone();
                zone.name = format!("owner-zone-{n:03}");
                let name = zone.name.clone();
                s.register_zone(zone);
                s.publish_to_zone(
                    &name,
                    ZoneContent::StreamText(private.into()),
                    &format!("owner-{n:03}"),
                    None,
                    None,
                    None,
                )
                .unwrap();
            }
            let shared = Arc::new(Mutex::new(s));
            let limited = diagnostics::render(Some(&shared), None, None).0;
            assert_eq!(limited["agents"].as_array().unwrap().len(), 64);
            assert_eq!(limited["omitted_records"], 1);
            assert!(limited["omitted_agents"].is_null()); // unseen distinct owners not counted
            let mut s = shared.lock().await;
            s.zone_registry.active_publishes.clear();
            let mut zone = template.clone();
            zone.name = "aggregate".into();
            zone.contention_policy = tze_hud_scene::ContentionPolicy::Stack { max_depth: 8 };
            zone.max_publishers = 8;
            s.register_zone(zone);
            for expiry in [10, 10, 20] {
                s.publish_to_zone(
                    "aggregate",
                    ZoneContent::StreamText(private.into()),
                    "retained",
                    None,
                    Some(clock.now_us() + expiry),
                    None,
                )
                .unwrap();
            }
            let mut oversized = template.clone();
            oversized.name = "x".repeat(252);
            let name = oversized.name.clone();
            s.register_zone(oversized);
            s.publish_to_zone(
                &name,
                ZoneContent::StreamText(private.into()),
                "retained",
                None,
                None,
                None,
            )
            .unwrap();
            drop(s);
            let limited = diagnostics::render(Some(&shared), None, None).0;
            let retained = &limited["agents"][0];
            assert_eq!(retained["omitted_records"], 1);
            assert_eq!(limited["omitted_records"], 1);
            assert_eq!(limited["omitted_agents"], 0);
            let aggregates = retained["surfaces"].as_array().unwrap();
            assert_eq!(aggregates.len(), 2);
            assert_eq!(
                aggregates
                    .iter()
                    .map(|row| row["count"].as_u64().unwrap())
                    .sum::<u64>(),
                3
            );
            assert_eq!(aggregates[0]["count"], 2);
            // Distinct sub-ms deadlines remain separate despite equal ceil-ms output.
            assert_eq!(
                aggregates[0]["expires_in_ms"],
                aggregates[1]["expires_in_ms"]
            );
        }
        crate::operator::status::set_displays(Vec::new(), Vec::new());
        if cfg!(target_os = "linux") {
            assert!(
                v["cpu_pct_2s"].is_number() && v["cpu_pct_avg"].is_number(),
                "{text}"
            );
        }
    }

    #[tokio::test]
    async fn admin_logs_returns_the_requested_tail() {
        use std::io::Write;
        let (_logs, src) = admin_source();
        let mut f = std::fs::File::create(&src.log_path).unwrap();
        for i in 0..20 {
            writeln!(f, "line {i}").unwrap();
        }
        drop(f);
        let get = |q: &'static str| {
            let src = &src;
            async move {
                handle_admin(
                    crate::http::AdminRoute::Logs,
                    &admin_get(q, Some("root-psk")),
                    src,
                )
                .await
            }
        };
        let r = get("/admin/logs?tail=5").await;
        assert_eq!(r.content_type, "text/plain; charset=utf-8");
        assert_eq!(
            String::from_utf8(r.body)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["line 15", "line 16", "line 17", "line 18", "line 19"]
        );
        assert_eq!(get("/admin/logs?tail=abc").await.status, 400);
    }

    #[tokio::test]
    async fn admin_routes_are_served_over_the_socket() {
        let (shutdown, handle, addr) = bind_loopback("k").await;
        // The dev PSK resolves to an unrestricted `*` identity: no admin.
        let r = http_raw(
            addr,
            "GET /admin/status HTTP/1.1\r\nAuthorization: Bearer k\r\n\r\n",
        )
        .await;
        assert!(
            r.starts_with("HTTP/1.1 403 ") && r.contains("NOT_ADMIN"),
            "{r}"
        );
        let r = http_raw(addr, "GET /admin/logs HTTP/1.1\r\n\r\n").await;
        assert!(r.starts_with("HTTP/1.1 401 "), "{r}");
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn mcp_http_rejects_ambiguous_requests_before_dispatch() {
        let (shutdown, handle, addr) = bind_loopback("k").await;
        let body = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#;
        let n = body.len();
        let auth = "Authorization: Bearer k\r\n";
        let cases = [
            (
                "400",
                format!("POST / HTTP/1.1\r\n{auth}Content-Length: x\r\n\r\n{body}"),
            ),
            (
                "400",
                format!(
                    "POST / HTTP/1.1\r\n{auth}Content-Length: {n}\r\nContent-Length: {n}\r\n\r\n{body}"
                ),
            ),
            (
                "400",
                format!(
                    "POST / HTTP/1.1\r\n{auth}Authorization: Bearer k\r\nContent-Length: {n}\r\n\r\n{body}"
                ),
            ),
            (
                "400",
                format!("POST / HTTP/1.1 junk\r\n{auth}Content-Length: {n}\r\n\r\n{body}"),
            ),
            (
                "501",
                format!("POST / HTTP/1.1\r\n{auth}Transfer-Encoding: chunked\r\n\r\n{body}"),
            ),
            (
                "400",
                format!("PO\tST / HTTP/1.1\r\n{auth}Content-Length: {n}\r\n\r\n{body}"),
            ),
            (
                "400",
                format!("POST / HTTP/1.1\r\n{auth}X: a\0b\r\nContent-Length: {n}\r\n\r\n{body}"),
            ),
            (
                "400",
                format!("POST / HTTP/1.1\r\n{auth}X: a\rb\r\nContent-Length: {n}\r\n\r\n{body}"),
            ),
            (
                "400",
                format!("POST / HTTP/1.1\r\n{auth}X: a\nb\r\nContent-Length: {n}\r\n\r\n{body}"),
            ),
            (
                "400",
                format!(
                    "POST / HTTP/1.1\r\n{auth}X: \x0bvalue\x0c\r\nContent-Length: {n}\r\n\r\n{body}"
                ),
            ),
            (
                "400",
                format!("POST / HTTP/1.1\r\n{auth}Transfer-Encoding : chunked\r\n\r\n{body}"),
            ),
            (
                "400",
                "POST / HTTP/1.1\r\nContent-Length: 1\r\n\r\n".to_owned(),
            ),
            (
                "400",
                format!(
                    "POST / HTTP/1.1\r\n{auth}Content-Length: {}\r\n\r\n{body}",
                    n + 1
                ),
            ),
        ];
        for (status, req) in cases {
            let r = http_raw(addr, &req).await;
            assert!(r.starts_with(&format!("HTTP/1.1 {status} ")), "{req}: {r}");
            assert!(!r.contains("jsonrpc"), "{r}");
        }
        let dropped = http_raw(
            addr,
            "POST / HTTP/1.1\r\nContent-Length: 18446744073709551616\r\n\r\n",
        )
        .await;
        assert!(
            dropped.is_empty(),
            "overflow must retain connection drop: {dropped}"
        );
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn mcp_server_binds_and_responds() {
        let (shutdown, handle, addr) = bind_loopback("test-psk").await;
        let body = r#"{"jsonrpc":"2.0","method":"ping","params":{},"id":1}"#;
        let response = http_post(addr, body, Some("test-psk")).await;
        assert!(response.starts_with("HTTP/1.1 200") && response.contains("\"result\""));

        // Signal shutdown.
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task panicked");
    }

    #[tokio::test]
    async fn mcp_http_tools_list_authenticated() {
        let (shutdown, handle, addr) = bind_loopback("test-key").await;
        let body = r#"{"jsonrpc":"2.0","method":"tools/list","params":{},"id":1}"#;
        let resp = http_post(addr, body, Some("test-key")).await;

        // Response should be HTTP 200 with a JSON-RPC result.
        assert!(
            resp.contains("HTTP/1.1 200"),
            "expected HTTP 200, got: {resp}"
        );
        assert!(
            resp.contains("\"result\""),
            "expected result field, got: {resp}"
        );

        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    async fn serve_fixture(
        config: McpServerConfig,
        fixture: crate::net_addrs::TailnetFixture,
    ) -> (ShutdownToken, tokio::task::JoinHandle<()>, Vec<SocketAddr>) {
        let shutdown = ShutdownToken::new();
        let (handle, addrs) = start_mcp_http_server_inner(
            make_scene(),
            config,
            shutdown.clone(),
            None,
            Default::default(),
            Default::default(),
            Arc::default(),
            None,
            Some(fixture),
        )
        .await
        .expect("bind");
        (shutdown, handle, addrs)
    }

    /// One server answers on every listener it is given (loopback plus, in
    /// production, each Tailscale address). 127.0.0.2 stands in for a second
    /// interface address without needing Tailscale.
    #[tokio::test]
    async fn mcp_http_tools_list_on_every_listener() {
        let rig = crate::pairing::tests::rig();
        let mut config = make_config(0, "root-psk");
        config.bind_addrs.push("127.0.0.2:0".parse().unwrap());
        config.late_tailnet_port = Some(9090);
        config.agents = admin_agents();
        config.pairing = Some(Arc::clone(&rig.pairing));
        rig.pairing.binds(&[]).lock().unwrap().clear();
        let (fixture, mut control) = crate::net_addrs::tailnet_fixture();
        let (shutdown, handle, addrs) = serve_fixture(config.clone(), fixture).await;
        assert_eq!(addrs.len(), 2);
        rig.pairing.open();
        let eager = rig
            .card
            .frame_state(crate::pairing::PairClock::wall_us(rig.clock.as_ref()));
        assert_eq!(
            eager.model.as_ref().unwrap().lines[1],
            format!("http://{}/mcp", addrs[0])
        );

        let body = r#"{"jsonrpc":"2.0","method":"tools/list","params":{},"id":1}"#;
        for addr in &addrs {
            let resp = http_post(*addr, body, Some("root-psk")).await;
            assert!(
                resp.contains("HTTP/1.1 200") && resp.contains("\"result\""),
                "tools/list on {addr} failed: {resp}"
            );
        }

        // The production watcher already has v4 in its successful seed. A
        // later v6 first fails, then recovers on an injected address event.
        control
            .addresses
            .send(vec![control.v4, control.v6])
            .unwrap();
        assert_eq!(control.next_attempt().await, (control.v6, None));
        let status_request =
            "GET /admin/status?cpu=0 HTTP/1.1\r\nAuthorization: Bearer root-psk\r\n\r\n";
        let status = http_raw(addrs[0], status_request).await;
        let status: serde_json::Value =
            serde_json::from_str(status.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(
            status["binds"].as_array().unwrap().len(),
            2,
            "failed late bind advertised"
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
        let response = http_post(late, body, Some("root-psk")).await;
        assert!(response.contains("HTTP/1.1 200") && response.contains("hud_publish"));
        let status = http_raw(late, status_request).await;
        let status: serde_json::Value =
            serde_json::from_str(status.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(status["binds"].as_array().unwrap().len(), 3);
        assert_eq!(
            rig.card
                .frame_state(crate::pairing::PairClock::wall_us(rig.clock.as_ref())),
            eager,
            "appended loopback leaves preferred endpoint unchanged"
        );
        assert!(
            status["binds"]
                .as_array()
                .unwrap()
                .contains(&serde_json::json!(late.to_string()))
        );

        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");

        // Fixture-only empty startup: exercise the production late-bind callback
        // on the first successful listener, without any real tailnet interface.
        let rig = crate::pairing::tests::rig();
        rig.pairing.binds(&[]).lock().unwrap().clear();
        let (fixture, mut control) = crate::net_addrs::tailnet_fixture();
        config.bind_addrs.clear();
        config.pairing = Some(Arc::clone(&rig.pairing));
        let (shutdown, handle, addrs) = serve_fixture(config, fixture).await;
        assert!(addrs.is_empty());
        rig.pairing.open();
        let before = rig
            .card
            .frame_state(crate::pairing::PairClock::wall_us(rig.clock.as_ref()));
        let code = rig.pairing.code().unwrap();
        assert_eq!(
            before.model.as_ref().unwrap().lines[1],
            "this machine, port 9090"
        );
        control.addresses.send(vec![control.v6]).unwrap();
        assert_eq!(control.next_attempt().await, (control.v6, None));
        assert_eq!(
            rig.card
                .frame_state(crate::pairing::PairClock::wall_us(rig.clock.as_ref())),
            before
        );
        control
            .fail
            .store(false, std::sync::atomic::Ordering::Release);
        control.addresses.send(vec![control.v6]).unwrap();
        let late = control.next_bound(control.v6).await;
        // A completed request also proves callback publication finished: the
        // accept loop starts only after the pairing refresh has returned.
        let response = http_post(late, body, Some("root-psk")).await;
        assert!(response.contains("HTTP/1.1 200") && response.contains("hud_publish"));
        let after = rig
            .card
            .frame_state(crate::pairing::PairClock::wall_us(rig.clock.as_ref()));
        let mut expected = before;
        let model = expected.model.as_mut().unwrap();
        model.lines[1] = format!("http://{late}/mcp");
        // PC-6: the late bind also adds the MCP row's Copy.
        let copy = tze_hud_compositor::SystemCardControlState {
            control: tze_hud_compositor::SystemCardControl::Mcp,
            hovered: false,
            pressed: false,
            copied: None,
        };
        model.controls.insert(1, copy);
        assert_eq!(after, expected);
        assert_eq!(
            rig.pairing.code().unwrap(),
            code,
            "same code and monotonic deadline"
        );
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    /// Network › Remote agents at the real listener seam: off at startup
    /// binds no tailnet address and runs no watcher; on late-binds IPv4 and
    /// IPv6; off ends a waiting tailnet connection and closes both listeners
    /// while loopback still serves and pairs loopback-only.
    #[tokio::test]
    async fn remote_agents_switch_cuts_and_rebinds_tailnet_listeners() {
        tokio::time::timeout(std::time::Duration::from_secs(15), verify_remote_switch())
            .await
            .expect("MCP switch or socket operation stalled");
    }

    async fn verify_remote_switch() {
        use std::sync::atomic::Ordering::Release;
        use tokio::{io::AsyncReadExt, net::TcpStream};
        let rig = crate::pairing::tests::rig();
        rig.pairing.binds(&[]).lock().unwrap().clear();
        let remote = rig.pairing.remote.clone();
        remote.set(false);
        let mut config = make_config(0, "root-psk");
        (config.late_tailnet_port, config.pairing) = (Some(9090), Some(Arc::clone(&rig.pairing)));
        config.agents = admin_agents();
        let (fixture, mut control) = crate::net_addrs::tailnet_fixture();
        fixture.already_bound.lock().unwrap().clear();
        control.fail.store(false, Release);
        let (shutdown, handle, addrs) = serve_fixture(config, fixture).await;
        let idle_while_off = async |control: &mut crate::net_addrs::TailnetControl| {
            control.switched(false).await;
            control
                .addresses
                .send(vec![control.v4, control.v6])
                .unwrap();
            // The fixture alone holds a receiver. No active watcher can bind.
            assert_eq!(control.addresses.receiver_count(), 1);
            assert!(matches!(
                control.attempts.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            assert_eq!(*rig.pairing.binds(&[]).lock().unwrap(), addrs);
        };
        idle_while_off(&mut control).await;

        remote.set(true);
        let v4 = control.next_bound(control.v4).await;
        let v6 = control.next_bound(control.v6).await;
        control.switched(true).await;
        let mut waiting = TcpStream::connect(v6).await.unwrap();
        let (peer, cut) = control.accepted.recv().await.expect("accepted connection");
        assert_eq!(peer, waiting.local_addr().unwrap());
        let started = std::time::Instant::now();
        remote.set(false);
        // A pending TCP connect or the request read timeout cannot prove a cut.
        cut.await.expect("switch must cut the waiting connection");
        let ended = waiting.read(&mut [0u8; 1]).await;
        assert!(matches!(ended, Ok(0) | Err(_)), "{ended:?}");
        drop(waiting);
        control.closed([v4, v6], started).await;
        let body = r#"{"jsonrpc":"2.0","method":"tools/list","params":{},"id":1}"#;
        let ok = http_post(addrs[0], body, Some("root-psk")).await;
        assert!(ok.contains("HTTP/1.1 200"));
        idle_while_off(&mut control).await;
        let req = "GET /admin/status?cpu=0 HTTP/1.1\r\nAuthorization: Bearer root-psk\r\n\r\n";
        let status = http_raw(addrs[0], req).await;
        let status: serde_json::Value =
            serde_json::from_str(status.split("\r\n\r\n").nth(1).unwrap()).unwrap();
        assert_eq!(status["remote_agents"], false, "{status}");
        assert_eq!(status["tailnet_inbound"]["state"], "not_applicable");
        rig.pairing.open();
        let reach = rig.pairing.reach();
        assert!(reach.remote_off && !reach.tailnet && reach.endpoint == addrs[0]);
        let code = rig.pairing.code().unwrap().0;
        let pair = format!(r#"{{"agent":"remote-x","code":"{code}"}}"#);
        let len = pair.len();
        let req = format!("POST /pair HTTP/1.1\r\nContent-Length: {len}\r\n\r\n{pair}");
        let paired = http_raw(addrs[0], &req).await;
        let expect = format!("\"mcp\":\"http://{}/mcp\"", addrs[0]);
        assert!(paired.contains(&expect), "{paired}");

        control.addresses.send(Vec::new()).unwrap();
        rig.pairing.open();
        let says_off = || {
            let now = crate::pairing::PairClock::wall_us(rig.clock.as_ref());
            let lines = rig.card.frame_state(now).model.expect("open card").lines;
            lines.iter().any(|l| l == crate::pairing::REMOTE_OFF)
        };
        assert!(says_off() && rig.pairing.firewall().last().is_some());
        remote.set(true);
        control.switched(true).await;
        assert!(!says_off(), "Off -> On cleared REMOTE_OFF");
        assert!(control.attempts.try_recv().is_err() && rig.pairing.firewall().last().is_none());
        control.addresses.send(vec![control.v4]).unwrap();
        let rebound = control.next_bound(control.v4).await;
        let reply = http_post(rebound, body, Some("root-psk")).await;
        assert!(reply.contains("HTTP/1.1 200") && reply.contains("hud_publish"));
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    /// Only the loopback listener is fatal: a Tailscale address that cannot
    /// bind (192.0.2.1 is not local) is skipped, a loopback failure is not.
    #[tokio::test]
    async fn mcp_http_only_loopback_bind_failure_is_fatal() {
        let cfg = |addrs: [&str; 2]| McpServerConfig {
            bind_addrs: addrs.iter().map(|a| a.parse().unwrap()).collect(),
            ..make_config(0, "k")
        };
        let shutdown = ShutdownToken::new();
        let (handle, addrs) = start_mcp_http_server(
            make_scene(),
            cfg(["127.0.0.1:0", "192.0.2.1:0"]),
            shutdown.clone(),
            None,
        )
        .await
        .expect("a failing non-loopback bind must not fail startup");
        assert_eq!(addrs.len(), 1);
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");

        assert!(
            start_mcp_http_server(
                make_scene(),
                cfg(["192.0.2.1:0", "127.0.0.1:0"]),
                ShutdownToken::new(),
                None,
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn mcp_http_unauthenticated_returns_error() {
        let (shutdown, handle, addr) = bind_loopback("real-key").await;
        // Send request with NO bearer token — should get an error response.
        let body = r#"{"jsonrpc":"2.0","method":"tools/list","params":{},"id":2}"#;
        let resp = http_post(addr, body, None).await;

        // HTTP status is always 200 (JSON-RPC over HTTP carries errors in body).
        assert!(resp.contains("HTTP/1.1 200"), "expected HTTP 200");
        // JSON-RPC body must contain "error".
        assert!(resp.contains("\"error\""), "expected error, got: {resp}");

        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn mcp_http_wrong_psk_returns_error() {
        let (shutdown, handle, addr) = bind_loopback("correct-key").await;
        // Send with wrong bearer token.
        let body = r#"{"jsonrpc":"2.0","method":"tools/list","params":{},"id":3}"#;
        let resp = http_post(addr, body, Some("wrong-key")).await;

        assert!(resp.contains("HTTP/1.1 200"));
        assert!(
            resp.contains("\"error\""),
            "expected auth error, got: {resp}"
        );

        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn mcp_http_hud_publish_authenticated() {
        // Share the existing process-wide collector: callsite interest is
        // process-wide even while other tests poll without a local subscriber.
        let _ = crate::pairing::tests::captured_logs();
        use tze_hud_scene::SceneId;
        use tze_hud_scene::types::{
            ContentionPolicy, GeometryPolicy, LayerAttachment, RenderingPolicy, ZoneDefinition,
            ZoneMediaType,
        };

        // Seed the scene with a zone so hud_publish has somewhere to write.
        let scene = make_scene();
        let rejected_root = tempfile::tempdir().unwrap();
        let missing_root = rejected_root
            .path()
            .join("synthetic-private-missing-bundle-root");
        let startup;
        {
            let mut s = scene.lock().await;
            s.zone_registry.zones.insert(
                "test-zone".to_string(),
                ZoneDefinition {
                    id: SceneId::new(),
                    name: "test-zone".to_string(),
                    description: "Test Zone".to_string(),
                    geometry_policy: GeometryPolicy::Relative {
                        x_pct: 0.0,
                        y_pct: 0.0,
                        width_pct: 1.0,
                        height_pct: 0.05,
                    },
                    accepted_media_types: vec![
                        ZoneMediaType::StreamText,
                        ZoneMediaType::ShortTextWithIcon,
                    ],
                    rendering_policy: RenderingPolicy::default(),
                    contention_policy: ContentionPolicy::LatestWins,
                    max_publishers: 4,
                    auto_clear_ms: None,
                    ephemeral: false,
                    layer_attachment: LayerAttachment::Content,
                },
            );
            let mut raw: tze_hud_config::raw::RawConfig = toml::from_str(
                r#"
                [[tabs]]
                name = "Main"
                default_tab = true
                [[tabs.widgets]]
                widget_type = "gauge"
                instance_id = "motion-gauge"
            "#,
            )
            .unwrap();
            raw.widget_bundles = Some(tze_hud_config::raw::RawWidgetBundles {
                paths: vec![missing_root.to_string_lossy().into_owned()],
            });
            let warnings = crate::widget_startup::init_widget_registry(
                &mut s,
                &raw,
                None,
                &std::collections::HashMap::new(),
                &tze_hud_config::themes::resolve_config_tokens(&Default::default()),
            )
            .unwrap()
            .warnings;
            startup = crate::operator::diagnostics::StartupDiagnostics::new(warnings);
            let mut second = s.widget_registry.instances["motion-gauge"].clone();
            second.instance_name = "second-gauge".into();
            s.widget_registry.register_instance(second);
        }

        {
            let mut s = scene.lock().await;
            let mut subtitle = s.zone_registry.zones["test-zone"].clone();
            subtitle.name = "subtitle".into();
            s.register_zone(subtitle);
        }
        let mut config = make_config(0, "test-key");
        let mut agents = tze_hud_scene::config::AgentDirectory::default();
        agents.insert(
            "first-agent",
            tze_hud_scene::config::hash_psk("test-key"),
            vec!["*".into(), "operator_admin".into()],
        );
        agents.insert(
            "second-agent",
            tze_hud_scene::config::hash_psk("second-key"),
            vec!["*".into()],
        );
        config.agents = agents.shared();
        config.startup = Some(startup);
        config.widget_transition_ms = tze_hud_config::tokens::resolve_motion_duration_ms(
            &std::collections::HashMap::from([("motion.state.ms".into(), "240".into())]),
            "motion.state.ms",
        );
        let defaults = config.publication_defaults.clone();
        let shutdown = ShutdownToken::new();

        let (handle, addrs) = start_mcp_http_server(scene.clone(), config, shutdown.clone(), None)
            .await
            .expect("bind");
        let addr = addrs[0];

        let body = r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"zone:test-zone","content":"hello from MCP"}},"id":4}"#;
        let resp = http_post(addr, body, Some("test-key")).await;

        assert!(resp.contains("HTTP/1.1 200"));
        assert!(
            resp.contains(r#"{\"expires_in_ms\":60000,\"ok\":true}"#),
            "expected a successful publish, got: {resp}"
        );
        let body = r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"widget:motion-gauge","params":{"level":0.75,"label":"CPU"}}},"id":5}"#;
        let resp = http_post(addr, body, Some("test-key")).await;
        assert!(resp.contains("HTTP/1.1 200"));
        {
            let scene = scene.lock().await;
            let record = &scene.widget_registry.active_publishes["motion-gauge"][0];
            assert_eq!(
                record.transition_ms, 240,
                "HTTP bridge must forward startup duration"
            );
            assert_eq!(
                record.params["level"],
                tze_hud_scene::types::WidgetParameterValue::F32(0.75)
            );
        }

        defaults.set_answer_window_ms(30_000);
        let question = r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"zone:test-zone","content":{"type":"notification","body":"Continue?","actions":[{"label":"Yes","callback_id":"yes"}]}}},"id":6}"#;
        let response = http_post(addr, question, Some("test-key")).await;
        assert!(
            response.contains(r#"{\"expires_in_ms\":30000,\"ok\":true}"#),
            "{response}"
        );
        defaults.set_answer_window_ms(120_000);
        let response = http_post(addr, question, Some("test-key")).await;
        assert!(
            response.contains(r#"{\"expires_in_ms\":120000,\"ok\":true}"#),
            "{response}"
        );

        let delayed = r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"zone:subtitle","content":"delayed","delay_ms":3000,"ttl_ms":20000}},"id":8}"#;
        let response = http_post(addr, delayed, Some("test-key")).await;
        assert!(response.contains(r#"{\"expires_in_ms\":23000,\"ok\":true}"#));
        let scene_guard = scene.lock().await;
        let batch = &scene_guard.scheduled_publications[0];
        let (hi, lo) = batch.id.as_uuid().as_u64_pair();
        let records: Vec<serde_json::Value> =
            String::from_utf8(crate::pairing::tests::captured_logs())
                .unwrap()
                .lines()
                .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
                .filter(|e| e["target"] == "tze_hud_delay_diagnostic")
                .collect();
        let enqueues: Vec<_> = records
            .iter()
            .filter(|e| e["fields"]["batch_hi"] == hi && e["fields"]["batch_lo"] == lo)
            .collect();
        assert_eq!(enqueues.len(), 1, "exactly one enqueue for this batch");
        let span_id = enqueues[0]["fields"]["request_span_id"].as_u64().unwrap();
        let own_records: Vec<_> = records
            .iter()
            .filter(|e| e["fields"]["request_span_id"] == span_id)
            .collect();
        assert_eq!(own_records.len(), 2, "request and enqueue for this span");
        let request = &own_records[0]["fields"];
        let enqueue = &own_records[1]["fields"];
        assert_eq!(request["event"], "delayed_request");
        assert_eq!(request["request_id"], 8);
        assert_eq!(request["request_span_id"], enqueue["request_span_id"]);
        assert!(request["request_span_id"].as_u64().is_some());
        assert_eq!(enqueue["batch_hi"], hi);
        assert_eq!(enqueue["batch_lo"], lo);
        assert_eq!(enqueue["present_at_wall_us"], batch.present_at_wall_us);
        assert_eq!(
            enqueue["scheduled_at_wall_us"].as_u64().unwrap() + 3_000_000,
            batch.present_at_wall_us,
            "the emitted scheduling sample must be the one used for this batch"
        );
        assert_eq!(
            enqueue["expires_at_wall_us"],
            batch.present_at_wall_us + 20_000_000
        );
        drop(scene_guard);

        // Both identities enter via the authenticated HTTP producer, then the
        // operator reads the same scene. Ordinary '*' permission cannot read it.
        for body in [
            r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"zone:subtitle","content":"synthetic-private-second-zone"}},"id":9}"#,
            r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"widget:second-gauge","params":{"level":0.5,"label":"synthetic-private-widget-label"}}},"id":10}"#,
        ] {
            let response = http_post(addr, body, Some("second-key")).await;
            assert!(response.starts_with("HTTP/1.1 200"), "{response}");
            assert!(response.contains(r#"\"ok\":true"#), "{response}");
        }
        let status = http_raw(
            addr,
            "GET /admin/status?cpu=0 HTTP/1.0\r\nAuthorization: Bearer test-key\r\n\r\n",
        )
        .await;
        assert!(status.starts_with("HTTP/1.1 200"), "{status}");
        let status: serde_json::Value =
            serde_json::from_str(status.split_once("\r\n\r\n").unwrap().1).unwrap();
        let holdings = status["holdings"]["agents"].as_array().unwrap();
        assert_eq!(holdings.len(), 2);
        for (agent, widget) in [
            ("first-agent", "widget:motion-gauge"),
            ("second-agent", "widget:second-gauge"),
        ] {
            let rows = holdings.iter().find(|row| row["id"] == agent).unwrap()["surfaces"]
                .as_array()
                .unwrap();
            assert!(rows.iter().any(|row| row["surface"] == widget));
            assert!(rows.iter().any(|row| row["kind"] == "zone"));
        }
        assert_eq!(status["warnings"]["state"], "pending");
        assert_eq!(
            status["warnings"]["items"][0]["code"],
            "WIDGET_BUNDLE_ROOT_UNREADABLE"
        );
        assert_eq!(status["warnings"]["items"][0]["subject"], "root:0");
        let diagnostics =
            serde_json::json!({"holdings":status["holdings"], "warnings":status["warnings"]})
                .to_string();
        for secret in [
            "synthetic-private",
            "hello from MCP",
            "Continue?",
            "CPU",
            "test-key",
            "second-key",
        ] {
            assert!(
                !diagnostics.contains(secret),
                "private detail in diagnostics: {secret}"
            );
        }
        for (bearer, code) in [("second-key", "403"), ("invalid-key", "401")] {
            let denied = http_raw(
                addr,
                &format!("GET /admin/status HTTP/1.0\r\nAuthorization: Bearer {bearer}\r\n\r\n"),
            )
            .await;
            assert!(denied.starts_with(&format!("HTTP/1.1 {code}")), "{denied}");
            assert!(!denied.contains("first-agent") && !denied.contains("holdings"));
        }
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }

    #[tokio::test]
    async fn mcp_server_shuts_down_cleanly() {
        let (shutdown, handle, _) = bind_loopback("key").await;
        // Trigger shutdown and verify the task exits within a reasonable time.
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), handle).await;
        assert!(
            result.is_ok(),
            "MCP server task did not exit within 2s after shutdown"
        );
        result
            .unwrap()
            .expect("MCP server task panicked during shutdown");
    }

    /// R10.9 S1–S3 + sibling folding `×` clause: `ScopeCloseHandle::close` ends
    /// the target scope and its linked sibling via `.4`'s `release_session` even
    /// while safe mode is active; the ended id then receives HTTP 404, re-inits
    /// cleanly, appends at the end, and reports `reattached: true` on its next
    /// portal publish, while sibling session B stays untouched.
    #[tokio::test]
    async fn dock_close_handle_ends_scope_and_sibling_and_reinit_serves() {
        let scene = make_scene();
        scene.lock().await.zone_registry = tze_hud_scene::types::ZoneRegistry::with_defaults();
        let clock = Arc::new(tze_hud_scene::TestClock::new(1_000));
        let portals =
            tze_hud_mcp::PortalHandle::new(tze_hud_portal::hub::PortalHub::default(), clock);
        let safe_mode = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let closer = ScopeCloseHandle::new();
        let config = make_config(0, "test-key");
        let config_agent_id = config
            .agents
            .load()
            .resolve("test-key", "")
            .unwrap()
            .agent_id;
        let shutdown = ShutdownToken::new();

        let (wake, mut renders) = tokio::sync::watch::channel(());
        let (handle, addrs) = start_mcp_http_server_with_scope_closer(
            Arc::clone(&scene),
            config,
            shutdown.clone(),
            Some(portals.clone()),
            tze_hud_scene::render_wake::RenderWakeNotifier::new(move || wake.send_replace(())),
            tze_hud_scene::render_wake::RenderWakeNotifier::default(),
            Arc::clone(&safe_mode),
            Some(closer.clone()),
        )
        .await
        .expect("bind");
        let addr = addrs[0];
        let post = |body: &str, sid: Option<&str>| {
            let sid_hdr = sid
                .map(|s| format!("Mcp-Session-Id: {s}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "POST /mcp HTTP/1.0\r\nHost: 127.0.0.1\r\nAuthorization: Bearer test-key\r\nContent-Type: application/json\r\n{sid_hdr}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            async move { http_raw(addr, &req).await }
        };
        let extract_sid = |resp: &str| -> String {
            resp.lines()
                .find_map(|line| {
                    let (k, v) = line.split_once(':')?;
                    k.eq_ignore_ascii_case("mcp-session-id")
                        .then(|| v.trim().to_owned())
                })
                .expect("Mcp-Session-Id header")
        };

        // Initialize A, linked sibling S (parent = A), and independent B.
        let init_a = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"_meta":{"tze-hud/label":"a"}}}"#;
        let sid_a = extract_sid(&post(init_a, None).await);
        let init_s = format!(
            r#"{{"jsonrpc":"2.0","id":1,"method":"initialize","params":{{"_meta":{{"tze.hud/parent":"{sid_a}"}}}}}}"#
        );
        let sid_s = extract_sid(&post(&init_s, None).await);
        let init_b = r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"_meta":{"tze-hud/label":"b"}}}"#;
        let sid_b = extract_sid(&post(init_b, None).await);

        let pub_note = r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"zone:notification-area","key":"k","content":{"body":"hi","actions":[{"label":"Ok","callback_id":"ok"}]}}}}"#;
        let pub_portal_main = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"portal:main","content":"hello"}}}"#;
        let pub_portal_b = r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"hud_publish","arguments":{"surface":"portal:b-log","content":"b-live"}}}"#;
        let clear_portal_main = r#"{"jsonrpc":"2.0","id":31,"method":"tools/call","params":{"name":"hud_clear","arguments":{"surface":"portal:main"}}}"#;
        assert!(post(pub_note, Some(&sid_a)).await.contains("HTTP/1.1 200"));
        assert!(
            post(pub_portal_main, Some(&sid_a))
                .await
                .contains("HTTP/1.1 200")
        );
        assert!(post(pub_note, Some(&sid_s)).await.contains("HTTP/1.1 200"));
        assert!(post(pub_note, Some(&sid_b)).await.contains("HTTP/1.1 200"));
        assert!(
            post(pub_portal_b, Some(&sid_b))
                .await
                .contains("HTTP/1.1 200")
        );

        // R10.9 S3: close A while safe mode is active; must end A and linked sibling S.
        safe_mode.store(true, std::sync::atomic::Ordering::Release);
        let agent_id = config_agent_id.as_str();
        let ns_a = tze_hud_scene::scope::scoped_namespace(agent_id, &sid_a);
        let ns_s = tze_hud_scene::scope::scoped_namespace(agent_id, &sid_s);
        let ns_b = tze_hud_scene::scope::scoped_namespace(agent_id, &sid_b);
        assert_eq!(scene.lock().await.scope_holdings(&ns_a).zones, 1);
        assert_eq!(scene.lock().await.scope_holdings(&ns_s).zones, 1);
        assert_eq!(scene.lock().await.scope_holdings(&ns_b).zones, 1);
        renders.mark_unchanged();
        assert!(closer.close(ns_a.clone()));
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            loop {
                renders
                    .changed()
                    .await
                    .expect("scope release wakes the renderer");
                let s = scene.lock().await;
                if s.scope_holdings(&ns_a).is_empty() && s.scope_holdings(&ns_s).is_empty() {
                    break;
                }
            }
        })
        .await
        .expect("close handle releases A and linked sibling S");
        assert!(portals.hub.lock().unwrap().list(&ns_a).is_empty());
        assert_eq!(scene.lock().await.scope_holdings(&ns_b).zones, 1);

        // R10.9 S2: old ids of A and S get HTTP 404; B stays live and neither
        // updating B's live portal nor B attaching portal:main may steal A's
        // reattached:true marker; then A re-inits and gets reattached:true once.
        safe_mode.store(false, std::sync::atomic::Ordering::Release);
        let ping = r#"{"jsonrpc":"2.0","id":4,"method":"ping"}"#;
        assert!(post(ping, Some(&sid_a)).await.starts_with("HTTP/1.1 404"));
        assert!(post(ping, Some(&sid_s)).await.starts_with("HTTP/1.1 404"));
        assert!(post(ping, Some(&sid_b)).await.starts_with("HTTP/1.1 200"));

        let b_update = post(pub_portal_b, Some(&sid_b)).await;
        assert!(b_update.starts_with("HTTP/1.1 200"), "{b_update}");
        assert!(
            b_update.contains(r#"\"reattached\":false"#)
                || b_update.contains(r#""reattached":false"#),
            "updating B's live portal must report reattached:false: {b_update}"
        );
        let b_main = post(pub_portal_main, Some(&sid_b)).await;
        assert!(b_main.starts_with("HTTP/1.1 200"), "{b_main}");
        assert!(
            b_main.contains(r#"\"reattached\":false"#) || b_main.contains(r#""reattached":false"#),
            "different session B attaching portal:main must not steal A's reattached flag: {b_main}"
        );
        assert!(
            post(clear_portal_main, Some(&sid_b))
                .await
                .starts_with("HTTP/1.1 200")
        );

        let sid_a2 = extract_sid(&post(init_a, None).await);
        assert_ne!(sid_a2, sid_a);
        let reattach = post(pub_portal_main, Some(&sid_a2)).await;
        assert!(reattach.starts_with("HTTP/1.1 200"), "{reattach}");
        assert!(
            reattach.contains(r#""reattached":true"#)
                || reattach.contains(r#"\"reattached\":true"#),
            "re-init portal publish must report reattached:true: {reattach}"
        );
        let second_a = post(pub_portal_main, Some(&sid_a2)).await;
        assert!(second_a.starts_with("HTTP/1.1 200"), "{second_a}");
        assert!(
            second_a.contains(r#"\"reattached\":false"#)
                || second_a.contains(r#""reattached":false"#),
            "second publish on live portal must report reattached:false: {second_a}"
        );

        shutdown.trigger(crate::threads::ShutdownReason::Clean);
        handle.await.expect("task");
    }
}
