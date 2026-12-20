//! Health handoff: replace the running process with a new one and keep the old
//! one if the new one is not healthy (T6 step 5).
//!
//! After first present, READY authenticates the replacement. Compatible
//! instances pass the last live snapshot through the child's private stdin.
//! Only a receipt travels back over loopback. Failure before that receipt
//! keeps the parent running. The child takes the mutex before binding ports.

use std::io::{self, Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// How long the old instance waits for the new one to report healthy.
pub const HANDOFF_TIMEOUT: Duration = Duration::from_secs(30);
/// How long the new instance retries binding a service port once it has taken
/// over (the old instance is still releasing it).
pub const BIND_RETRY: Duration = Duration::from_secs(10);
/// Pause between bind attempts.
const BIND_RETRY_STEP: Duration = Duration::from_millis(100);
/// Poll step while waiting for the child.
const POLL_STEP: Duration = Duration::from_millis(5);
/// Longest a single connection may take to deliver its line.
const CONN_READ_CAP: Duration = Duration::from_secs(1);
/// Longest READY line accepted.
const MAX_LINE: u64 = 4096;

/// Stops this instance cleanly (shutdown token plus an event-loop wake).
pub type Quit = Arc<dyn Fn() + Send + Sync>;

#[derive(Debug, thiserror::Error)]
pub enum HandoffError {
    #[error("could not open the handoff listener: {0}")]
    Listen(#[source] io::Error),
    #[error("could not start the new instance: {0}")]
    Spawn(#[source] io::Error),
    #[error("the new instance did not report ready within {0:?}")]
    Timeout(Duration),
    #[error("the new instance exited before reporting ready ({0})")]
    ChildExited(String),
    #[error("Fix the configuration at line {0}, column {1} and retry")]
    ConfigAt(u32, u32),
    #[error("Check the configuration file and retry")]
    Config,
    #[error("the new instance sent an invalid ready report: {0}")]
    BadReady(&'static str),
    #[error("could not check the new instance: {0}")]
    Wait(#[source] io::Error),
}

// ── Protocol ─────────────────────────────────────────────────────────────────

/// Where the new instance reports back, and the shared secret proving it is
/// the child that was started. Rendered as `127.0.0.1:<port>:<nonce>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChildSpec {
    pub addr: SocketAddr,
    pub nonce: String,
}

impl ChildSpec {
    /// Parse `127.0.0.1:<port>:<nonce>`. Only loopback and a plain
    /// alphanumeric nonce are accepted.
    pub fn parse(text: &str) -> Result<Self, String> {
        let mut parts = text.splitn(3, ':');
        let (Some(ip), Some(port), Some(nonce)) = (parts.next(), parts.next(), parts.next()) else {
            return Err(format!("expected <ip>:<port>:<nonce>, got {text:?}"));
        };
        let ip: Ipv4Addr = ip
            .parse()
            .map_err(|_| format!("handoff address {ip:?} is not an IPv4 address"))?;
        if !ip.is_loopback() {
            return Err(format!("handoff address {ip} is not loopback"));
        }
        let port: u16 = port
            .parse()
            .ok()
            .filter(|p| *p != 0)
            .ok_or_else(|| format!("handoff port {port:?} is not a valid port"))?;
        if !(8..=64).contains(&nonce.len()) || !nonce.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return Err("handoff nonce must be 8-64 alphanumeric characters".into());
        }
        Ok(Self {
            addr: SocketAddr::from((ip, port)),
            nonce: nonce.to_owned(),
        })
    }

    /// The value that follows `--handoff`.
    pub fn arg_value(&self) -> String {
        format!("{}:{}", self.addr, self.nonce)
    }

    fn fresh(addr: SocketAddr) -> Self {
        Self {
            addr,
            nonce: random_nonce(),
        }
    }
}

/// 16 bytes from the OS CSPRNG, hex encoded. No fallback: without randomness
/// the restart fails rather than using a guessable nonce.
fn random_nonce() -> String {
    let mut bytes = [0u8; 16];
    getrandom::fill(&mut bytes).expect("OS random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The new instance's ready report: `READY {json}\n`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Ready {
    #[serde(default)]
    pub transfer: bool,
    #[serde(default)]
    pub update_failure: bool,
    pub version: String,
    pub sha: String,
    pub pid: u32,
    pub nonce: String,
}

fn ready_line(ready: &Ready) -> String {
    let report = serde_json::to_string(ready).unwrap_or_default();
    format!("READY {report}\n")
}

fn parse_ready_line(line: &str, spec: &ChildSpec) -> Result<Ready, HandoffError> {
    use subtle::ConstantTimeEq;
    let valid = |nonce: &str| bool::from(spec.nonce.as_bytes().ct_eq(nonce.as_bytes()));
    let bad = HandoffError::BadReady("invalid startup report");
    let line = line.trim_end();
    if let Some(body) = line.strip_prefix("CONFIG ") {
        let (_, location) = body.split_once(' ').filter(|(n, _)| valid(n)).ok_or(bad)?;
        let location: Option<(u32, u32)> = serde_json::from_str(location)
            .map_err(|_| HandoffError::BadReady("invalid location"))?;
        return Err(match location {
            Some((l, c)) => HandoffError::ConfigAt(l, c),
            None => HandoffError::Config,
        });
    }
    let body = line.strip_prefix("READY ").ok_or(bad)?;
    let ready: Ready =
        serde_json::from_str(body).map_err(|_| HandoffError::BadReady("malformed READY json"))?;
    if !valid(&ready.nonce) {
        return Err(HandoffError::BadReady("wrong nonce"));
    }
    Ok(ready)
}

/// The arguments for the relaunch: this process's own argv minus any previous
/// `--handoff [spec]`. The caller appends the new `--handoff <spec>`.
pub fn child_args(original: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(original.len());
    let mut it = original.iter().peekable();
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--updated-from" => {
                it.next();
            }
            "--handoff" => {
                it.next_if(|value| !value.starts_with("--"));
            }
            s if s.starts_with("--handoff=") || s.starts_with("--updated-from=") => {}
            _ => out.push(arg.clone()),
        }
    }
    out
}

// ── Old side ─────────────────────────────────────────────────────────────────

/// The new instance, as the old side sees it.
pub trait ChildProc: Send {
    /// `Some(description)` once the child has exited.
    fn try_wait(&mut self) -> io::Result<Option<String>>;
    fn pipe(&mut self) -> Option<Box<dyn Write + Send>> {
        None
    }
    /// Stop the child and reap it. Best effort.
    fn kill(&mut self);
}

impl ChildProc for std::process::Child {
    fn pipe(&mut self) -> Option<Box<dyn Write + Send>> {
        Some(Box::new(self.stdin.take()?))
    }

    fn try_wait(&mut self) -> io::Result<Option<String>> {
        std::process::Child::try_wait(self).map(|s| s.map(|s| s.to_string()))
    }

    fn kill(&mut self) {
        let _ = std::process::Child::kill(self);
        let _ = self.wait();
    }
}

/// Start `exe` with `args` plus `--handoff <spec>`, detached from this process
/// so it outlives it.
pub fn spawn_child(
    exe: &Path,
    args: &[String],
    spec: &ChildSpec,
) -> io::Result<Box<dyn ChildProc>> {
    spawn_child_with(exe, args, &[], spec)
}

/// [`spawn_child`] with `extra` arguments (fixed by the caller, never from a
/// request) appended after the cleaned argv.
pub fn spawn_child_with(
    exe: &Path,
    args: &[String],
    extra: &[String],
    spec: &ChildSpec,
) -> io::Result<Box<dyn ChildProc>> {
    let mut cmd = std::process::Command::new(exe);
    cmd.args(child_args(args))
        .args(extra)
        .arg("--handoff")
        .arg(spec.arg_value())
        .env(PIPE, &spec.nonce)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        use windows::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, DETACHED_PROCESS};
        cmd.creation_flags((CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS).0);
    }
    Ok(Box::new(cmd.spawn()?))
}

/// Start the new instance via `spawn` and wait up to `timeout` for it to
/// report ready. On success `on_ready` runs (the caller shuts this instance
/// down) and the child is left running. On any failure the child is killed and
/// nothing else happens: the caller keeps running.
pub fn handoff(
    spawn: impl FnOnce(&ChildSpec) -> io::Result<Box<dyn ChildProc>>,
    timeout: Duration,
    on_ready: impl FnOnce(),
) -> Result<Ready, HandoffError> {
    replace(spawn, timeout, on_ready, None)
}

pub(super) fn replace(
    spawn: impl FnOnce(&ChildSpec) -> io::Result<Box<dyn ChildProc>>,
    timeout: Duration,
    on_ready: impl FnOnce(),
    live: Option<&Live>,
) -> Result<Ready, HandoffError> {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).map_err(HandoffError::Listen)?;
    listener
        .set_nonblocking(true)
        .map_err(HandoffError::Listen)?;
    let spec = ChildSpec::fresh(listener.local_addr().map_err(HandoffError::Listen)?);
    let deadline = Instant::now() + timeout;
    let mut child = spawn(&spec).map_err(HandoffError::Spawn)?;
    let report = wait_ready(&listener, &spec, child.as_mut(), deadline, timeout);
    let result = report.and_then(|(ready, stream)| {
        if ready.transfer {
            let pipe = child.pipe().ok_or(HandoffError::BadReady("missing pipe"))?;
            transfer(live, ready.update_failure, pipe, stream, deadline, on_ready)
                .map_err(HandoffError::Wait)?;
        } else {
            on_ready();
        }
        Ok(ready)
    });
    if result.is_err() {
        child.kill();
    }
    result
}

fn wait_ready(
    listener: &TcpListener,
    spec: &ChildSpec,
    child: &mut dyn ChildProc,
    deadline: Instant,
    timeout: Duration,
) -> Result<(Ready, TcpStream), HandoffError> {
    loop {
        if Instant::now() >= deadline {
            return Err(HandoffError::Timeout(timeout));
        }
        if let Some(status) = child.try_wait().map_err(HandoffError::Wait)? {
            return Err(HandoffError::ChildExited(status));
        }
        match listener.accept() {
            // Anything else that connects (wrong nonce, junk, silence) is
            // dropped and the wait goes on, so a stray local connection cannot
            // burn the attempt.
            Ok((mut stream, _)) => match read_ready(&mut stream, spec, deadline, timeout) {
                Ok(report) => return Ok((report, stream)),
                Err(e @ (HandoffError::Config | HandoffError::ConfigAt(..))) => return Err(e),
                _ => continue,
            },
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
            Err(e) => return Err(HandoffError::Listen(e)),
        }
        std::thread::sleep(POLL_STEP.min(deadline.saturating_duration_since(Instant::now())));
    }
}

fn read_ready(
    stream: &mut TcpStream,
    spec: &ChildSpec,
    deadline: Instant,
    timeout: Duration,
) -> Result<Ready, HandoffError> {
    stream.set_nonblocking(false).map_err(HandoffError::Wait)?;
    read_ready_with(spec, deadline, timeout, Instant::now, |bytes, remaining| {
        stream.set_read_timeout(Some(remaining))?;
        stream.read(bytes)
    })
}

/// Bound the entire line, not each fragment. The private callbacks let tests
/// advance time at read boundaries without a wall-clock trickle fixture.
fn read_ready_with(
    spec: &ChildSpec,
    deadline: Instant,
    timeout: Duration,
    mut now: impl FnMut() -> Instant,
    mut read: impl FnMut(&mut [u8], Duration) -> io::Result<usize>,
) -> Result<Ready, HandoffError> {
    let line_deadline = deadline.min(now() + CONN_READ_CAP);
    let mut line = Vec::new();
    while line.len() < MAX_LINE as usize {
        let remaining = line_deadline
            .checked_duration_since(now())
            .filter(|left| !left.is_zero())
            .ok_or(HandoffError::Timeout(timeout))?;
        let mut bytes = [0; 512];
        let capacity = bytes.len().min(MAX_LINE as usize - line.len());
        let count = match read(&mut bytes[..capacity], remaining) {
            Ok(count) => count,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                ) =>
            {
                return Err(HandoffError::Timeout(timeout));
            }
            Err(e) => return Err(HandoffError::Wait(e)),
        };
        if now() >= line_deadline {
            return Err(HandoffError::Timeout(timeout));
        }
        let end = bytes[..count].iter().position(|b| *b == b'\n');
        line.extend_from_slice(&bytes[..end.map_or(count, |i| i + 1)]);
        if count == 0 || end.is_some() {
            break;
        }
    }
    if line.is_empty() {
        return Err(HandoffError::BadReady("connection closed without a line"));
    }
    let line = String::from_utf8(line)
        .map_err(|e| HandoffError::Wait(io::Error::new(io::ErrorKind::InvalidData, e)))?;
    let report = parse_ready_line(&line, spec);
    if now() >= line_deadline {
        return Err(HandoffError::Timeout(timeout));
    }
    report
}

// ── Restart (POST /admin/restart) ────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestartError {
    /// A restart is already in progress.
    Busy,
    /// The restart thread could not be started.
    Unavailable,
}

type Spawner = dyn Fn(&ChildSpec) -> io::Result<Box<dyn ChildProc>> + Send + Sync;

/// The one in-flight flag for everything that replaces the running exe
/// (restart and update): either endpoint answers BUSY while the other runs.
/// Cheap to clone; share one between the handles.
#[derive(Clone, Default)]
pub struct Busy {
    active: Arc<AtomicBool>,
    #[cfg(test)]
    finished: Option<std::sync::mpsc::Sender<bool>>,
    pub(super) live: Arc<OnceLock<Live>>,
}

/// Holds [`Busy`] until dropped, so an early return or a panic cannot wedge
/// it. [`Self::keep`] is for the one case where this instance is about to exit.
pub struct BusyGuard {
    flag: Arc<AtomicBool>,
    keep: bool,
}

impl Busy {
    pub fn try_acquire(&self) -> Option<BusyGuard> {
        if self.active.swap(true, Ordering::AcqRel) {
            return None;
        }
        Some(BusyGuard {
            flag: Arc::clone(&self.active),
            keep: false,
        })
    }
}

impl BusyGuard {
    /// Stay busy for good (the process is shutting down).
    pub fn keep(mut self) {
        self.keep = true;
    }
}

impl Drop for BusyGuard {
    fn drop(&mut self) {
        if !self.keep {
            self.flag.store(false, Ordering::Release);
        }
    }
}

struct RestartInner {
    spawn: Box<Spawner>,
    quit: Quit,
    timeout: Duration,
    busy: Busy,
    in_flight: AtomicBool,
    last: Mutex<Option<Result<Ready, String>>>,
}

/// Relaunches this exe with its own argv through [`handoff`]. One restart at a
/// time; cheap to clone.
#[derive(Clone)]
pub struct RestartHandle(Arc<RestartInner>);

impl std::fmt::Debug for RestartHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RestartHandle").finish_non_exhaustive()
    }
}

impl RestartHandle {
    pub(crate) fn install(&self, live: Live, gate: Option<&BindGate>) {
        if let Some(gate) = gate {
            let _ = gate.live.set(live.clone());
        }
        let _ = self.0.busy.live.set(live);
    }

    /// Restart `exe` with `original_args` (this process's own argv).
    pub fn new(exe: PathBuf, original_args: Vec<String>, quit: Quit, busy: Busy) -> Self {
        let spawn: Box<Spawner> = Box::new(move |spec| spawn_child(&exe, &original_args, spec));
        Self::with_spawner(spawn, quit, HANDOFF_TIMEOUT, busy)
    }

    pub fn with_spawner(spawn: Box<Spawner>, quit: Quit, timeout: Duration, busy: Busy) -> Self {
        Self(Arc::new(RestartInner {
            spawn,
            quit,
            timeout,
            busy,
            in_flight: AtomicBool::new(false),
            last: Mutex::new(None),
        }))
    }

    pub fn in_flight(&self) -> bool {
        self.0.in_flight.load(Ordering::Acquire)
    }

    /// Start a restart in the background and return at once. The caller
    /// answers 202; the outcome shows up in [`Self::last_json`].
    pub fn request(&self) -> Result<(), RestartError> {
        struct InFlight(Arc<RestartInner>, Option<BusyGuard>);
        impl Drop for InFlight {
            fn drop(&mut self) {
                if let Some(guard) = self.1.take() {
                    self.0.in_flight.store(false, Ordering::Release);
                    drop(guard);
                }
            }
        }
        let guard = self.0.busy.try_acquire().ok_or(RestartError::Busy)?;
        self.0.in_flight.store(true, Ordering::Release);
        let mut inflight = InFlight(Arc::clone(&self.0), Some(guard));
        let _worker = std::thread::Builder::new()
            .name("restart".into())
            .spawn(move || {
                let inner = &inflight.0;
                let result = replace(
                    &inner.spawn,
                    inner.timeout,
                    || (inner.quit)(),
                    inner.busy.live.get(),
                );
                let ok = result.is_ok();
                match &result {
                    Ok(ready) => {
                        tracing::info!(pid = ready.pid, "restart: replacement ready, shutting down")
                    }
                    Err(e) => tracing::error!(error = %e, "restart failed; staying up"),
                }
                *inner.last.lock().unwrap_or_else(|e| e.into_inner()) =
                    Some(result.map_err(|e| e.to_string()));
                if ok && let Some(guard) = inflight.1.take() {
                    guard.keep();
                }
            })
            .map_err(|_| RestartError::Unavailable)?;
        #[cfg(test)]
        self.0.busy.track(_worker);
        Ok(())
    }

    /// `last_restart` for `/admin/status`: `null` until a restart finishes.
    pub fn last_json(&self) -> Value {
        match &*self.0.last.lock().unwrap_or_else(|e| e.into_inner()) {
            None => Value::Null,
            Some(Ok(r)) => json!({"ok": true, "pid": r.pid, "error": Value::Null}),
            Some(Err(why)) => json!({"ok": false, "pid": Value::Null, "error": why}),
        }
    }
}

// ── New side ─────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GateState {
    Closed,
    Open,
    Failed,
}

/// Holds back the new instance's service ports until it has taken over from
/// the old one. Cheap to clone.
#[derive(Clone)]
pub struct BindGate {
    tx: Arc<tokio::sync::watch::Sender<GateState>>,
    #[cfg(test)]
    progress: Option<std::sync::mpsc::Sender<tests::GateStep>>,
    quit: Arc<OnceLock<Quit>>,
    live: Arc<OnceLock<Live>>,
}

impl std::fmt::Debug for BindGate {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BindGate").finish_non_exhaustive()
    }
}

impl BindGate {
    pub fn closed() -> Self {
        Self {
            tx: Arc::new(tokio::sync::watch::channel(GateState::Closed).0),
            #[cfg(test)]
            progress: None,
            quit: Arc::new(OnceLock::new()),
            live: Arc::default(),
        }
    }

    /// Where a failed takeover stops this instance. Set once by the runtime.
    pub fn install_quit(&self, quit: Quit) {
        let _ = self.quit.set(quit);
    }

    /// The old instance is gone; listeners may bind.
    pub fn open(&self) {
        self.tx.send_replace(GateState::Open);
    }

    /// The takeover failed (or a port never freed): stop this instance.
    pub fn fail(&self, why: &str) {
        tracing::error!(%why, "handoff takeover failed; shutting down");
        self.tx.send_replace(GateState::Failed);
        if let Some(quit) = self.quit.get() {
            quit();
        }
    }

    /// Wait for the gate: `true` once open, `false` if the takeover failed.
    pub async fn wait(&self) -> bool {
        let mut rx = self.tx.subscribe();
        loop {
            match *rx.borrow_and_update() {
                GateState::Open => return true,
                GateState::Failed => return false,
                GateState::Closed => {
                    #[cfg(test)]
                    self.report(tests::GateStep::Waiting);
                }
            }
            if rx.changed().await.is_err() {
                return false;
            }
        }
    }
}

/// Call `attempt` until it succeeds or `window` has passed (the last error is
/// returned).
pub async fn retry_bind<T>(
    window: Duration,
    mut attempt: impl FnMut() -> io::Result<T>,
) -> io::Result<T> {
    use tokio::time::Instant;
    let deadline = Instant::now() + window;
    loop {
        match attempt() {
            Ok(v) => return Ok(v),
            Err(e) if Instant::now() >= deadline => return Err(e),
            Err(_) => tokio::time::sleep(BIND_RETRY_STEP).await,
        }
    }
}

/// Everything the new instance needs: where to report, and the gate.
#[derive(Clone)]
pub struct HandoffChild {
    spec: ChildSpec,
    gate: BindGate,
    fired: Arc<AtomicBool>,
}

impl std::fmt::Debug for HandoffChild {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HandoffChild")
            .field("addr", &self.spec.addr)
            .finish_non_exhaustive()
    }
}

impl HandoffChild {
    pub fn new(spec: ChildSpec) -> Self {
        Self {
            spec,
            gate: BindGate::closed(),
            fired: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn gate(&self) -> &BindGate {
        &self.gate
    }

    /// Call when the first frame has been submitted. Once only (later calls
    /// are a cheap no-op). Never blocks the caller: reports READY, waits for
    /// the single-instance mutex, then opens the gate.
    pub fn first_present(&self) {
        self.first_present_with(super::install::acquire_single_instance);
    }

    fn first_present_with(
        &self,
        acquire: impl FnOnce(Duration) -> io::Result<super::install::Acquire> + Send + 'static,
    ) {
        if self.fired.swap(true, Ordering::AcqRel) {
            return;
        }
        let (spec, gate) = (self.spec.clone(), self.gate.clone());
        let spawned = std::thread::Builder::new()
            .name("handoff-ready".into())
            .spawn(move || {
                if let Err(e) = receive(&spec, gate.live.get()) {
                    return gate.fail(&format!("could not report ready: {e}"));
                }
                match acquire(super::install::HANDOFF_WAIT) {
                    Ok(super::install::Acquire::Acquired(guard)) => {
                        tracing::info!("handoff: took over the single-instance mutex");
                        gate.open();
                        // Hold the mutex (this thread parks) until the process exits.
                        loop {
                            std::thread::park();
                            let _held = &guard;
                        }
                    }
                    Ok(super::install::Acquire::AlreadyRunning) => {
                        gate.fail(
                            "the previous instance did not release the single-instance mutex",
                        );
                    }
                    Err(e) => {
                        gate.fail(&format!("could not acquire the single-instance mutex: {e}"));
                    }
                }
            });
        if let Err(e) = spawned {
            self.gate
                .fail(&format!("could not start the handoff thread: {e}"));
        }
    }
}

const PIPE: &str = "TZE_HUD_HANDOFF_PIPE_V1";
const LIMIT: u64 = 16 * 1024 * 1024;
type Snapshot = (Value, Value, tze_hud_portal::hub::PortalTransfer);

// The optional tail keeps the original two-element packet for older peers.
#[derive(Serialize, Deserialize)]
struct Packet(
    String,
    Option<Snapshot>,
    #[serde(default, skip_serializing_if = "Option::is_none")] Option<super::update::Step>,
);

#[derive(Clone)]
pub(crate) struct Live {
    pub update: super::update::LastUpdate,
    pub server: Arc<tze_hud_mcp::McpServer>,
    pub portals: tze_hud_mcp::PortalHandle,
    pub agents: tze_hud_scene::config::SharedAgents,
    pub wake: tze_hud_scene::render_wake::RenderWakeNotifier,
    pub paused: Arc<AtomicBool>,
}

fn invalid() -> io::Error {
    io::Error::other("incompatible session transfer")
}

fn transfer(
    live: Option<&Live>,
    include_failure: bool,
    mut pipe: Box<dyn Write + Send>,
    mut stream: TcpStream,
    deadline: Instant,
    quit: impl FnOnce(),
) -> io::Result<()> {
    // Keep both stores locked until shutdown or rollback. Only the launched
    // child can read the receipt. Never write session data to a TCP peer.
    let policy = |l: &Live| (l.agents.load_full(), l.paused.load(Ordering::Acquire));
    let initial = live.map(policy);
    let send = |snapshot: Option<Snapshot>| {
        let receipt = random_nonce();
        let mut bytes = vec![0; LIMIT as usize];
        let mut output = io::Cursor::new(bytes.as_mut_slice());
        let failure = live
            .filter(|_| include_failure)
            .and_then(|l| l.update.lock().unwrap().as_ref()?.as_ref().err().copied());
        let packet = Packet(receipt, snapshot, failure);
        serde_json::to_writer(&mut output, &packet).map_err(|_| invalid())?;
        let len = output.position() as usize;
        bytes.truncate(len);
        // A blocked pipe cannot extend the takeover deadline. Killing a
        // stalled child closes the read end and releases the writer.
        std::thread::Builder::new().spawn(move || pipe.write_all(&bytes))?;
        let mut reply = [0; 32];
        let cutoff = deadline.min(Instant::now() + Duration::from_secs(2));
        let mut rest = &mut reply[..];
        while !rest.is_empty() {
            stream.set_read_timeout(Some(cutoff.saturating_duration_since(Instant::now())))?;
            let n = stream.read(rest)?;
            if n == 0 {
                return Err(invalid());
            }
            rest = &mut rest[n..];
        }
        if reply != packet.0.as_bytes() || Instant::now() >= cutoff {
            return Err(invalid());
        }
        if let (Some((before, paused)), Some((after, now))) = (&initial, live.map(policy))
            && (!Arc::ptr_eq(before, &after) || *paused != now)
        {
            return Err(invalid());
        }
        quit();
        Ok(())
    };
    let Some(live) = live else { return send(None) };
    let scene = live.server.scene_handle();
    let (scene, hub) = loop {
        if Instant::now() >= deadline {
            return Err(invalid());
        }
        if let Ok(scene) = scene.try_lock()
            && let Ok(hub) = live.portals.hub.try_lock()
        {
            break (scene, hub);
        }
        std::thread::sleep(POLL_STEP);
    };
    let (agents, paused) = initial.as_ref().unwrap();
    if *paused {
        return send(None);
    }
    let (scopes, owners) = live.server.handoff(agents);
    send(Some((scopes, scene.handoff(&owners), hub.handoff(&owners))))
}

/// Send the READY line to the old instance.
pub fn report_ready(spec: &ChildSpec) -> io::Result<()> {
    receive(spec, None)
}

pub(crate) fn dock_ready(scene: &tze_hud_scene::SceneGraph) -> bool {
    scene.dock_projection().is_some() || scene.dock_types().next().is_none()
}

fn receive(spec: &ChildSpec, live: Option<&Live>) -> io::Result<()> {
    const DOCK_WAIT: Duration = Duration::from_secs(10);
    let live = live.filter(|_| std::env::var(PIPE).as_ref() == Ok(&spec.nonce));
    // The first frame may precede the display report. Wait before READY so
    // the old process keeps serving and the receipt deadline hasn't started.
    if let Some(live) = live {
        let scene = live.server.scene_handle();
        let deadline = Instant::now() + DOCK_WAIT;
        while !scene.try_lock().is_ok_and(|s| dock_ready(&s)) {
            if Instant::now() >= deadline {
                return Err(io::Error::other("dock layout unavailable"));
            }
            std::thread::sleep(POLL_STEP);
        }
    }
    let ready = Ready {
        transfer: live.is_some(),
        update_failure: true,
        version: env!("CARGO_PKG_VERSION").to_owned(),
        sha: super::status::build_sha(),
        pid: std::process::id(),
        nonce: spec.nonce.clone(),
    };
    let mut stream = TcpStream::connect_timeout(&spec.addr, Duration::from_secs(5))?;
    stream.write_all(ready_line(&ready).as_bytes())?;
    if let Some(live) = live {
        let Packet(receipt, state, failure) =
            serde_json::from_reader(io::stdin().lock().take(LIMIT + 1)).map_err(|_| invalid())?;
        if let Some((scopes, content, portals)) = state {
            let scene = live.server.scene_handle();
            let mut scene = scene.blocking_lock();
            let restored = live.server.restore(&live.agents.load(), &mut scene, scopes);
            let owners = restored.ok_or_else(invalid)?;
            if !dock_ready(&scene) || !scene.restore_handoff(&owners, content) {
                return Err(invalid());
            }
            let handle = &live.portals;
            let mut hub = handle.hub.lock().unwrap();
            hub.restore_handoff(&owners, portals, handle.clock.now_us());
            drop(hub);
            drop(scene);
            live.wake.notify();
        }
        // Installed updates already recorded success. Paused restarts have no scene.
        if let Some(step) = failure {
            live.update.lock().unwrap().get_or_insert(Err(step));
        }
        stream.write_all(receipt.as_bytes())?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::sync::{atomic::AtomicUsize, mpsc};

    const GUARD: Duration = Duration::from_secs(5);

    impl Busy {
        /// Wait for the real worker, including guard drops during unwinding.
        pub(crate) fn observed() -> (Self, Box<dyn Fn() -> bool>) {
            let (tx, rx) = mpsc::channel();
            let finished = move || rx.recv_timeout(GUARD).expect("worker exit");
            let busy = Self {
                finished: Some(tx),
                ..Default::default()
            };
            (busy, Box::new(finished))
        }

        pub(in crate::operator) fn track(&self, worker: std::thread::JoinHandle<()>) {
            if let Some(tx) = self.finished.clone() {
                std::thread::spawn(move || {
                    let _ = tx.send(worker.join().is_ok());
                });
            }
        }
    }

    pub(crate) fn parked() -> (Box<Spawner>, impl Fn()) {
        let (tx, rx) = mpsc::channel();
        let rx = Mutex::new(rx);
        let spawn = move |_: &ChildSpec| {
            rx.lock().unwrap().recv_timeout(GUARD).unwrap();
            Err(io::Error::other("controlled spawn failure"))
        };
        (Box::new(spawn), move || tx.send(()).unwrap())
    }

    #[derive(Debug, Eq, PartialEq)]
    pub(crate) enum GateStep {
        Waiting,
        Rejected(io::ErrorKind),
    }

    impl BindGate {
        pub(crate) fn observed() -> (Self, impl Fn() -> GateStep) {
            let (tx, rx) = mpsc::channel();
            let gate = Self {
                progress: Some(tx),
                ..Self::closed()
            };
            (gate, move || rx.recv_timeout(GUARD).expect("gate progress"))
        }

        pub(crate) fn report(&self, step: GateStep) {
            if let Some(tx) = &self.progress {
                let _ = tx.send(step);
            }
        }
    }

    #[test]
    fn paused_transfer_can_carry_a_failure_and_accept_legacy_packets() {
        let legacy = json!(["receipt", null]);
        let old: Packet = serde_json::from_value(legacy.clone()).unwrap();
        assert!(old.2.is_none());
        assert_eq!(serde_json::to_value(old).unwrap(), legacy);
        let paused = json!(["receipt", null, "Rollback"]);
        let new: Packet = serde_json::from_value(paused.clone()).unwrap();
        assert_eq!(serde_json::to_value(new).unwrap(), paused);
        assert!(serde_json::from_value::<Packet>(json!(["receipt", null, "raw"])).is_err());
    }

    const SHORT: Duration = Duration::from_millis(150);

    /// A stand-in for the new instance: runs `script` on a thread when
    /// started, and reports whether it was killed.
    #[derive(Default)]
    struct Fake {
        exited: Arc<Mutex<Option<String>>>,
        killed: Arc<AtomicBool>,
    }

    impl ChildProc for Fake {
        fn pipe(&mut self) -> Option<Box<dyn Write + Send>> {
            Some(Box::new(io::sink()))
        }
        fn try_wait(&mut self) -> io::Result<Option<String>> {
            Ok(self.exited.lock().unwrap().clone())
        }
        fn kill(&mut self) {
            self.killed.store(true, Ordering::SeqCst);
        }
    }

    enum Behaviour {
        /// Junk and a closed connection arrive first; the real READY follows.
        StrayThenReady,
        Ready,
        WrongNonce,
        Silent,
        LostReceipt,
        InvalidConfig,
        ExitEarly,
    }

    fn run(behaviour: Behaviour, timeout: Duration) -> (Result<Ready, HandoffError>, bool, usize) {
        let killed = Arc::new(AtomicBool::new(false));
        let k = killed.clone();
        let mut shutdowns = 0;
        let result = handoff(
            move |spec| {
                let exited = Arc::new(Mutex::new(None));
                match behaviour {
                    Behaviour::WrongNonce => {
                        // Queue the wrong report before the deadline check.
                        let mut wrong = spec.clone();
                        wrong.nonce = "wrongnonce".into();
                        report_ready(&wrong)?;
                    }
                    Behaviour::Ready | Behaviour::StrayThenReady => {
                        let spec = spec.clone();
                        let stray = matches!(behaviour, Behaviour::StrayThenReady);
                        std::thread::spawn(move || {
                            if stray {
                                let _ = TcpStream::connect(spec.addr);
                                if let Ok(mut c) = TcpStream::connect(spec.addr) {
                                    let _ = c.write_all(b"GET / HTTP/1.1\r\n\r\n");
                                }
                            }
                            report_ready(&spec).unwrap()
                        });
                    }
                    Behaviour::LostReceipt => {
                        let mut stream = TcpStream::connect(spec.addr)?;
                        let ready = json!({"version":"v","sha":"s","pid":1,"nonce":spec.nonce,"transfer":true});
                        writeln!(stream, "READY {ready}")?;
                    }
                    Behaviour::InvalidConfig => {
                        let mut stream = TcpStream::connect(spec.addr)?;
                        writeln!(stream, "CONFIG {} [67,19]", spec.nonce)?;
                    }
                    Behaviour::Silent => {}
                    Behaviour::ExitEarly => *exited.lock().unwrap() = Some("exit status: 3".into()),
                }
                Ok(Box::new(Fake { exited, killed: k }))
            },
            timeout,
            || shutdowns += 1,
        );
        (result, killed.load(Ordering::SeqCst), shutdowns)
    }

    #[test]
    fn ready_with_the_right_nonce_shuts_the_old_instance_down_and_keeps_the_child() {
        let (result, killed, shutdowns) = run(Behaviour::Ready, Duration::from_secs(5));
        let ready = result.unwrap();
        assert_eq!(ready.pid, std::process::id());
        assert!(!killed);
        assert_eq!(shutdowns, 1);
    }

    #[test]
    fn wrong_nonce_silence_and_early_exit_kill_the_child_and_keep_the_old_instance() {
        use HandoffError::{BadReady, Config, ConfigAt};
        // A wrong nonce is ignored (not an instant failure), so it times out.
        for behaviour in [Behaviour::WrongNonce, Behaviour::Silent] {
            assert!(matches!(
                run(behaviour, SHORT),
                (Err(HandoffError::Timeout(_)), true, 0)
            ));
        }
        let failure = |b| run(b, Duration::from_secs(5));
        let lost = failure(Behaviour::LostReceipt);
        assert!(matches!(lost, (Err(HandoffError::Wait(_)), true, 0)));
        let exited = failure(Behaviour::ExitEarly);
        assert!(matches!(
            exited,
            (Err(HandoffError::ChildExited(_)), true, 0)
        ));
        assert!(matches!(
            failure(Behaviour::InvalidConfig),
            (Err(ConfigAt(67, 19)), true, 0)
        ));

        // Queue the report before spawn returns: an expired attempt must not
        // accept READY just because it is already waiting in the listener.
        for (valid, exited) in [(true, false), (false, false), (true, true)] {
            let killed = Arc::new(AtomicBool::new(false));
            let mut shutdowns = 0;
            let k = killed.clone();
            let r = handoff(
                move |spec| {
                    let mut report = spec.clone();
                    if !valid {
                        report.nonce = "wrongnonce".into();
                    }
                    report_ready(&report).unwrap();
                    Ok(Box::new(Fake {
                        exited: Arc::new(Mutex::new(exited.then(|| "exit status: 3".into()))),
                        killed: k,
                    }))
                },
                if exited { GUARD } else { Duration::ZERO },
                || shutdowns += 1,
            );
            if exited {
                assert!(matches!(r, Err(HandoffError::ChildExited(_))), "{r:?}");
            } else {
                assert!(matches!(r, Err(HandoffError::Timeout(_))), "{r:?}");
            }
            assert!(killed.load(Ordering::SeqCst));
            assert_eq!(shutdowns, 0);
        }

        use std::cell::{Cell, RefCell};
        let spec = ChildSpec::parse("127.0.0.1:1:abcdef0123456789").unwrap();
        let report = |body| parse_ready_line(&format!("CONFIG {body}"), &spec).unwrap_err();
        for body in [
            "wrongnonce [1,2]",
            "abcdef0123456789 invalid",
            "abcdef0123456789 [1,2,3]",
        ] {
            assert!(matches!(report(body), BadReady(_)));
        }
        assert!(matches!(report("abcdef0123456789 null"), Config));
        let start = Instant::now();
        let r = read_ready_with(
            &spec,
            start,
            Duration::ZERO,
            || start,
            |_, _| panic!("an expired read must not start"),
        );
        assert!(matches!(r, Err(HandoffError::Timeout(_))));

        let line = ready_line(&Ready {
            transfer: false,
            update_failure: false,
            version: "test".into(),
            sha: "test".into(),
            pid: 42,
            nonce: spec.nonce.clone(),
        });
        let stray = line.replace(&spec.nonce, "wrongnonce");
        assert!(matches!(
            parse_ready_line(&stray, &spec),
            Err(BadReady("wrong nonce"))
        ));

        // Both the shorter attempt and the one-second connection cap bound
        // all fragments together. Progress cannot refresh either deadline.
        for timeout in [SHORT, HANDOFF_TIMEOUT] {
            let budget = timeout.min(CONN_READ_CAP);
            let clock = Cell::new(start);
            let waits = RefCell::new(Vec::new());
            let r = read_ready_with(
                &spec,
                start + timeout,
                timeout,
                || clock.get(),
                |bytes, remaining| {
                    waits.borrow_mut().push(remaining);
                    clock.set(clock.get() + budget / 2);
                    bytes[0] = b'R';
                    Ok(1)
                },
            );
            assert!(matches!(r, Err(HandoffError::Timeout(_))));
            assert_eq!(*waits.borrow(), [budget, budget / 2]);
            assert_eq!(clock.get(), start + budget);

            // Even a complete, correct READY received at the cutoff is late.
            clock.set(start);
            let reads = Cell::new(0);
            let r = read_ready_with(
                &spec,
                start + timeout,
                timeout,
                || clock.get(),
                |bytes, remaining| {
                    assert_eq!(remaining, budget);
                    reads.set(reads.get() + 1);
                    clock.set(start + budget);
                    bytes[..line.len()].copy_from_slice(line.as_bytes());
                    Ok(line.len())
                },
            );
            assert!(matches!(r, Err(HandoffError::Timeout(_))));
            assert_eq!(reads.get(), 1);
        }
    }

    #[test]
    fn stray_connections_do_not_burn_the_attempt() {
        let (r, killed, shutdowns) = run(Behaviour::StrayThenReady, Duration::from_secs(5));
        assert!(r.is_ok(), "{r:?}");
        assert!(!killed && shutdowns == 1);
    }

    #[test]
    fn spawn_failure_is_an_error_and_nothing_shuts_down() {
        let shut = Arc::new(AtomicBool::new(false));
        let s = Arc::clone(&shut);
        let r = handoff(
            |_| Err(io::Error::other("no such exe")),
            SHORT,
            move || s.store(true, Ordering::SeqCst),
        );
        assert!(matches!(r, Err(HandoffError::Spawn(_))));
        assert!(!shut.load(Ordering::SeqCst));
    }

    #[test]
    fn handoff_spec_round_trips_and_rejects_non_loopback_or_odd_nonces() {
        let spec = ChildSpec::parse("127.0.0.1:4242:abcdef0123456789").unwrap();
        assert_eq!(ChildSpec::parse(&spec.arg_value()).unwrap(), spec);
        for bad in [
            "10.0.0.1:4242:abcdef0123456789",
            "127.0.0.1:0:abcdef0123456789",
            "127.0.0.1:4242:short",
            "127.0.0.1:4242:abc def0123456789",
            "127.0.0.1:4242",
            "localhost:4242:abcdef0123456789",
        ] {
            assert!(ChildSpec::parse(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn child_args_drop_a_previous_handoff_and_add_nothing_else() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let paths = super::super::install::InstallPaths::from_dirs(
            std::path::Path::new(r"C:\Local AppData"),
            std::path::Path::new(r"C:\Roaming AppData"),
        );
        let base = paths
            .launch_args()
            .into_iter()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect::<Vec<_>>();
        assert_eq!(child_args(&base), base);
        let mut bare = base.clone();
        bare.push("--handoff".into());
        assert_eq!(child_args(&bare), base);
        let mut spec = a(&["--handoff", "127.0.0.1:1:abcdef0123"]);
        spec.extend(base.clone());
        assert_eq!(child_args(&spec), base);
        spec.extend(a(&["--updated-from", "abc1234"]));
        let restarted = child_args(&spec);
        assert_eq!(restarted, base);
        assert_eq!(child_args(&restarted), base);
        let ports = ["--mcp-port", "9"];
        for prefix in [
            &["--handoff=127.0.0.1:1:abcdef0123"][..],
            &["--updated-from", "abc1234"],
            &["--updated-from=abc1234"],
            &["--handoff"],
        ] {
            assert_eq!(child_args(&a(&[prefix, &ports].concat())), ports);
        }
    }

    #[test]
    fn restart_is_single_flight_and_failure_leaves_it_retryable() {
        for panic in [false, true] {
            let (busy, finished) = Busy::observed();
            let (release, blocked) = mpsc::channel();
            let blocked = Mutex::new(blocked);
            let calls = Arc::new(AtomicUsize::new(0));
            let count = calls.clone();
            let h = RestartHandle::with_spawner(
                Box::new(move |_| {
                    if count.fetch_add(1, Ordering::SeqCst) == 0 {
                        blocked.lock().unwrap().recv_timeout(GUARD).unwrap();
                        assert!(!panic, "controlled restart spawner panic");
                        return Ok(Box::<Fake>::default());
                    }
                    Err(io::Error::other("retry reached spawner"))
                }),
                Arc::new(|| panic!("failed restart must not quit")),
                Duration::ZERO,
                busy,
            );
            assert_eq!(h.last_json(), Value::Null);
            h.request().unwrap();
            assert!(h.in_flight());
            assert_eq!(h.request(), Err(RestartError::Busy));
            release.send(()).unwrap();
            assert_eq!(finished(), !panic);
            assert!(!h.in_flight());
            if panic {
                assert_eq!(h.last_json(), Value::Null);
            } else {
                assert_eq!(h.last_json()["ok"], false);
                let timeout = HandoffError::Timeout(Duration::ZERO);
                assert_eq!(h.last_json()["error"], timeout.to_string());
            }

            h.request().unwrap();
            assert!(finished());
            assert!(!h.in_flight());
            let result = h.last_json();
            assert_eq!(result["ok"], false);
            assert!(
                result["error"]
                    .as_str()
                    .unwrap()
                    .contains("retry reached spawner")
            );
            assert_eq!(calls.load(Ordering::SeqCst), 2);
        }
    }

    #[test]
    fn busy_guard_releases_on_drop_and_panic_but_not_when_kept() {
        let busy = Busy::default();
        let g = busy.try_acquire().unwrap();
        assert!(busy.try_acquire().is_none());
        drop(g);
        let b = busy.clone();
        let _ = std::thread::spawn(move || {
            let _g = b.try_acquire().unwrap();
            panic!("holder panics");
        })
        .join();
        busy.try_acquire().unwrap().keep();
        assert!(busy.try_acquire().is_none());
    }

    #[tokio::test]
    async fn mutex_acquisition_error_does_not_authorize_instance_takeover() {
        use super::super::install::{self, InstallError, InstallPaths};
        use std::cell::Cell;
        use std::io::BufRead;

        // The same polling helper used around CreateMutexW must propagate an
        // error without manufacturing ownership, even with time left to wait.
        let denied = || io::Error::from(io::ErrorKind::PermissionDenied);
        let probes = Cell::new(0);
        let outcome = install::acquire_with(install::HANDOFF_WAIT, || {
            probes.set(probes.get() + 1);
            Err(denied())
        });
        assert!(matches!(outcome, Err(e) if e.kind() == io::ErrorKind::PermissionDenied));
        assert_eq!(probes.get(), 1);

        // Execute the real install orchestration. A signalled predecessor is
        // not confirmed gone: no file staging, registry write or relaunch.
        let dir = tempfile::tempdir().unwrap();
        let paths = InstallPaths::from_dirs(&dir.path().join("L"), &dir.path().join("R"));
        let download = dir.path().join("download.exe");
        std::fs::create_dir_all(&paths.install_dir).unwrap();
        std::fs::write(&paths.exe, "previous").unwrap();
        std::fs::write(&download, "replacement").unwrap();
        let mutations = Cell::new(0);
        let installed = install::install_with(
            &download,
            &paths,
            "default config",
            || true,
            |wait| {
                assert_eq!(wait, Duration::from_secs(15));
                install::acquire_with(wait, || Err(denied()))
            },
            |_| {
                mutations.set(mutations.get() + 1);
                Ok(())
            },
            |_, _| {
                mutations.set(mutations.get() + 1);
                Ok(())
            },
        );
        assert!(matches!(installed, Err(InstallError::Io { source, .. })
            if source.kind() == io::ErrorKind::PermissionDenied));
        assert_eq!(std::fs::read_to_string(&paths.exe).unwrap(), "previous");
        assert!(!paths.old_exe.exists());
        assert!(!paths.config_file.exists());
        assert_eq!(mutations.get(), 0);

        // The actual first-submission worker reports READY before attempting
        // ownership. An error must fail its real gate and invoke shutdown.
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        let spec = ChildSpec::fresh(listener.local_addr().unwrap());
        let child = HandoffChild::new(spec.clone());
        let (quit_tx, quit_rx) = std::sync::mpsc::channel();
        child.gate().install_quit(Arc::new(move || {
            quit_tx.send(()).unwrap();
        }));
        let waiting = tokio::spawn({
            let gate = child.gate().clone();
            async move { gate.wait().await }
        });
        child.first_present_with(move |wait| {
            assert_eq!(wait, install::HANDOFF_WAIT);
            install::acquire_with(wait, || Err(denied()))
        });
        assert!(
            !tokio::time::timeout(Duration::from_secs(5), waiting)
                .await
                .unwrap()
                .unwrap()
        );
        quit_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert_eq!(*child.gate().tx.borrow(), GateState::Failed);
        let (report, _) = listener.accept().unwrap();
        report
            .set_read_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        let mut line = String::new();
        std::io::BufReader::new(report)
            .read_line(&mut line)
            .unwrap();
        assert_eq!(
            parse_ready_line(&line, &spec).unwrap().pid,
            std::process::id()
        );
        child.first_present_with(|_| panic!("first submission must only run once"));
        assert!(!child.gate().wait().await);
    }

    #[tokio::test(start_paused = true)]
    async fn gate_opens_fails_and_retry_bind_gives_up() {
        let gate = BindGate::closed();
        let quits = Arc::new(AtomicUsize::new(0));
        let q = Arc::clone(&quits);
        gate.install_quit(Arc::new(move || {
            q.fetch_add(1, Ordering::SeqCst);
        }));
        let mut waiter = std::pin::pin!(gate.wait());
        let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
        assert!(waiter.as_mut().poll(&mut cx).is_pending());
        gate.open();
        assert!(tokio::time::timeout(GUARD, waiter).await.unwrap());

        let failed = BindGate::closed();
        let fq = Arc::clone(&quits);
        failed.install_quit(Arc::new(move || {
            fq.fetch_add(10, Ordering::SeqCst);
        }));
        failed.fail("test");
        assert!(!tokio::time::timeout(GUARD, failed.wait()).await.unwrap());
        assert_eq!(
            quits.load(Ordering::SeqCst),
            10,
            "only the failed gate quits"
        );

        let mut tries = 0;
        let ok = retry_bind(Duration::from_secs(2), || {
            tries += 1;
            if tries < 3 {
                Err(io::Error::other("busy"))
            } else {
                Ok(tries)
            }
        })
        .await;
        assert_eq!(ok.unwrap(), 3);
        let start = tokio::time::Instant::now();
        let mut retries = Vec::new();
        let err = retry_bind(SHORT, || -> io::Result<()> {
            retries.push(start.elapsed().as_millis());
            Err(io::ErrorKind::AddrInUse.into())
        });
        let error = tokio::time::timeout(GUARD, err).await.unwrap().unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::AddrInUse);
        assert_eq!(retries, [0, 100, 200]);
    }
}
