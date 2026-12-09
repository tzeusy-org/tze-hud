//! First-run pairing (`POST /pair`).
//!
//! While pairing is open the HUD shows a 6-digit one-time code and its address
//! on the system card. The owner gives the code to an agent, which trades it
//! for a freshly generated PSK:
//!
//! ```text
//! curl -s host:9090/pair -d '{"agent":"claude","code":"482913"}'
//! -> {"agent":"claude","psk":"<64 hex>","mcp":"http://100.x.y.z:9090/mcp","grpc":"100.x.y.z:50051"}
//! ```
//!
//! Pairing is open at startup while no agent exists, and again after the owner
//! asks for it (`tze_hud --pair`, the pairing chord). A code is single use and
//! valid for five minutes. Five wrong guesses replace the code. The third
//! such replacement closes pairing for 60 seconds instead. Only the SHA-256
//! of the PSK is stored (`agents.toml`). Neither the code nor the PSK is ever
//! logged.
//!
//! `PairingState` is the pure decision core: every method that depends on
//! the clock takes `now` (docs/invariants.md section 9). [`Pairing`] wires it
//! to the agent store, the system card, and the HTTP route.

use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;
use subtle::ConstantTimeEq;
use tze_hud_config::agents_file::{self, AgentChange, AgentRecord};

use crate::agent_store::AgentStore;

use crate::http::{OperatorCode, OperatorError, Response};
use crate::shell::system_card::{SystemCard, SystemCardHandle};

/// How long a code stays valid.
pub(crate) const CODE_TTL: Duration = Duration::from_secs(5 * 60);
/// Wrong guesses a code survives; the next one replaces it.
pub(crate) const MAX_BAD_ATTEMPTS: u32 = 5;
/// Forced replacements per opening before pairing cools down: the last one
/// closes pairing instead of issuing a code.
const MAX_REGENERATIONS: u32 = 3;
/// How long pairing stays closed after too many failed codes.
const COOLDOWN: Duration = Duration::from_secs(60);

const CODE_DIGITS: usize = 6;
const CODE_SPACE: u32 = 1_000_000;

/// Draw a code from `next_word` by rejection sampling: words from the biased
/// tail of the `u32` range are discarded so every code is equally likely.
fn sample_code(mut next_word: impl FnMut() -> u32) -> [u8; CODE_DIGITS] {
    let limit = u32::MAX - u32::MAX % CODE_SPACE;
    let n = loop {
        let word = next_word();
        if word < limit {
            break word % CODE_SPACE;
        }
    };
    let mut digits = [b'0'; CODE_DIGITS];
    let mut rest = n;
    for d in digits.iter_mut().rev() {
        *d = b'0' + (rest % 10) as u8;
        rest /= 10;
    }
    digits
}

fn os_word() -> u32 {
    let mut bytes = [0u8; 4];
    getrandom::fill(&mut bytes).expect("OS random source");
    u32::from_le_bytes(bytes)
}

/// A code shown to the owner. Deliberately not `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct IssuedCode {
    pub code: String,
    pub expires_at: Instant,
}

/// Result of opening pairing.
#[derive(Clone, PartialEq, Eq)]
enum Opened {
    Code(IssuedCode),
    CoolingDown,
}

/// Result of one submitted code.
#[derive(Clone, PartialEq, Eq)]
enum Attempt {
    /// Right code: it is spent and pairing is closed.
    Accepted,
    /// Wrong code. `next` says what the failure did to the open code.
    Wrong { next: AfterWrong },
    /// Pairing is not open (never opened, spent, expired, or cooling down).
    Closed,
}

/// What a wrong guess did to the code.
#[derive(Clone, PartialEq, Eq)]
enum AfterWrong {
    /// Same code, fewer attempts left.
    Unchanged,
    /// Too many guesses: the old code is dead and this one replaces it.
    Regenerated(IssuedCode),
    /// Too many regenerations: pairing is closed for [`COOLDOWN`].
    CoolingDown,
}

struct OpenCode {
    digits: [u8; CODE_DIGITS],
    expires_at: Instant,
    bad_attempts: u32,
}

/// The pairing decisions, with no I/O and no clock of its own.
pub(crate) struct PairingState {
    next_word: Box<dyn FnMut() -> u32 + Send>,
    open: Option<OpenCode>,
    regenerations: u32,
    cooldown_until: Option<Instant>,
}

impl PairingState {
    fn new(next_word: impl FnMut() -> u32 + Send + 'static) -> Self {
        Self {
            next_word: Box::new(next_word),
            open: None,
            regenerations: 0,
            cooldown_until: None,
        }
    }

    /// Pairing state fed by the OS random source.
    fn system() -> Self {
        Self::new(os_word)
    }

    fn cooling_down(&self, now: Instant) -> bool {
        self.cooldown_until.is_some_and(|until| now < until)
    }

    fn issue(&mut self, now: Instant) -> IssuedCode {
        let digits = sample_code(&mut self.next_word);
        let expires_at = now + CODE_TTL;
        self.open = Some(OpenCode {
            digits,
            expires_at,
            bad_attempts: 0,
        });
        IssuedCode {
            code: String::from_utf8_lossy(&digits).into_owned(),
            expires_at,
        }
    }

    /// Open pairing with a fresh code, replacing any open one, unless cooling
    /// down.
    fn open_at(&mut self, now: Instant) -> Opened {
        if self.cooling_down(now) {
            return Opened::CoolingDown;
        }
        self.cooldown_until = None;
        self.regenerations = 0;
        Opened::Code(self.issue(now))
    }

    /// The code that can be redeemed now, if any.
    fn current_at(&self, now: Instant) -> Option<IssuedCode> {
        let open = self.open.as_ref().filter(|_| self.is_open_at(now))?;
        Some(IssuedCode {
            code: String::from_utf8_lossy(&open.digits).into_owned(),
            expires_at: open.expires_at,
        })
    }

    /// Whether pairing is closed after too many wrong codes.
    fn is_cooling_down_at(&self, now: Instant) -> bool {
        self.cooling_down(now)
    }

    /// Whether a code can currently be redeemed.
    fn is_open_at(&self, now: Instant) -> bool {
        !self.cooling_down(now) && self.open.as_ref().is_some_and(|o| now <= o.expires_at)
    }

    /// Check a submitted code. The comparison is constant time.
    fn attempt_at(&mut self, now: Instant, submitted: &str) -> Attempt {
        if !self.is_open_at(now) {
            self.open = None;
            return Attempt::Closed;
        }
        let open = self.open.as_mut().expect("is_open_at checked");
        let matches = submitted.len() == CODE_DIGITS
            && bool::from(open.digits.as_slice().ct_eq(submitted.as_bytes()));
        if matches {
            self.open = None;
            self.regenerations = 0;
            return Attempt::Accepted;
        }
        open.bad_attempts += 1;
        if open.bad_attempts < MAX_BAD_ATTEMPTS {
            return Attempt::Wrong {
                next: AfterWrong::Unchanged,
            };
        }
        self.regenerations += 1;
        if self.regenerations >= MAX_REGENERATIONS {
            self.open = None;
            self.cooldown_until = Some(now + COOLDOWN);
            return Attempt::Wrong {
                next: AfterWrong::CoolingDown,
            };
        }
        Attempt::Wrong {
            next: AfterWrong::Regenerated(self.issue(now)),
        }
    }

    /// Re-open after a failed redemption (the spent code could not be used).
    fn reopen_after_failure(&mut self, now: Instant) -> IssuedCode {
        self.issue(now)
    }
}

/// Time source for pairing: monotonic for expiry, wall for the card.
pub(crate) trait PairClock: Send + Sync {
    fn now(&self) -> Instant;
    fn wall_us(&self) -> u64;
}

struct SystemPairClock;

impl PairClock for SystemPairClock {
    fn now(&self) -> Instant {
        Instant::now()
    }

    fn wall_us(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_micros() as u64)
    }
}

/// `POST /pair` request body.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PairRequest {
    agent: String,
    code: String,
    #[serde(default)]
    admin: bool,
}

/// Agent ids are `[a-z0-9-]{1,32}`.
fn valid_agent_id(id: &str) -> bool {
    (1..=32).contains(&id.len())
        && id
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

fn new_psk() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("OS random source");
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// ISO 8601-compatible UTC timestamp (`YYYY-MM-DDTHH:MM:SSZ`) for `paired_at`.
fn rfc3339_utc(wall_us: u64) -> String {
    let secs = wall_us / 1_000_000;
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil-from-days (Howard Hinnant), valid for the proleptic Gregorian calendar.
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3_600,
        rem % 3_600 / 60,
        rem % 60
    )
}

/// The pairing service behind `POST /pair`, the system card, and the owner's
/// triggers (`--pair`, the pairing chord).
pub struct Pairing {
    state: Mutex<PairingState>,
    agents: Arc<AgentStore>,
    card: SystemCardHandle,
    /// Successfully adopted gRPC listeners, updated after handoff and late binds.
    grpc_binds: Arc<Mutex<Vec<SocketAddr>>>,
    clock: Arc<dyn PairClock>,
    /// Addresses the HTTP port is bound on; shared with `/admin/status`.
    binds: Arc<Mutex<Vec<SocketAddr>>>,
    /// Windows Firewall check for the tailnet address, shared with `/admin/status`.
    firewall: Arc<crate::firewall::FirewallProbe>,
    /// The control panel's Connect card is showing the code, so the system
    /// card stays away until the card is left ([`Pairing::leave_panel`]).
    in_panel: AtomicBool,
    /// The open code came from the Connect card, which promises "not admin":
    /// `POST /pair` refuses `admin` until the next [`Pairing::open`].
    panel_code: AtomicBool,
    /// A background firewall check is running (the panel asks every second).
    probing: Arc<AtomicBool>,
    /// When the endpoint was last seen on a local interface, and whether it
    /// was (Tailscale can go down after the bind).
    endpoint_seen: Mutex<Option<(Instant, SocketAddr, bool)>>,
    /// This PC's addresses ([`crate::net_addrs::local_ips`]; fixed in tests).
    local_ips: fn() -> Vec<std::net::IpAddr>,
    /// Network › Remote agents; off leaves only loopback in `binds`.
    pub(crate) remote: crate::net_addrs::RemoteAgents,
}

/// How long [`Pairing::reach`] trusts its last interface check.
const ENDPOINT_CHECK_TTL: Duration = Duration::from_secs(5);

/// Where agents should reach this HUD, as the Connect card states it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Reach {
    /// The MCP port's address to hand out (tailnet when bound).
    pub endpoint: SocketAddr,
    /// `endpoint` is a Tailscale address.
    pub tailnet: bool,
    /// The other IP family's tailnet bind: some clients route only one.
    pub other: Option<SocketAddr>,
    /// Network › Remote agents is off: only this PC can connect.
    pub remote_off: bool,
    /// Windows Firewall's verdict for the tailnet address; `None` while it
    /// is being checked.
    pub firewall: Option<crate::firewall::TailnetInbound>,
}

/// The open card's line while Network › Remote agents is off.
pub(crate) const REMOTE_OFF: &str =
    "Remote agents is off: turn it on in Network to pair from another machine";

/// The card's warning, only when Windows Firewall blocks the tailnet address.
fn firewall_warning(firewall: Option<&crate::firewall::TailnetInbound>) -> Option<String> {
    firewall
        .is_some_and(crate::firewall::TailnetInbound::is_blocked)
        .then(|| {
            let fix = crate::firewall::FIX_HINT;
            format!("Windows Firewall blocks remote agents: {fix}")
        })
}

impl std::fmt::Debug for Pairing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Pairing").finish_non_exhaustive()
    }
}

impl Pairing {
    pub(crate) fn new(
        state: PairingState,
        clock: Arc<dyn PairClock>,
        agents: Arc<AgentStore>,
        card: SystemCardHandle,
        grpc_port: u16,
        remote: crate::net_addrs::RemoteAgents,
    ) -> Self {
        let binds: Arc<Mutex<Vec<SocketAddr>>> = Arc::default();
        Self {
            state: Mutex::new(state),
            agents,
            card,
            grpc_binds: Arc::default(),
            clock,
            firewall: Arc::new(crate::firewall::FirewallProbe::system(
                Arc::clone(&binds),
                remote.clone(),
                vec![grpc_port],
            )),
            binds,
            in_panel: Default::default(),
            panel_code: Default::default(),
            probing: Default::default(),
            endpoint_seen: Mutex::default(),
            local_ips: crate::net_addrs::local_ips,
            remote,
        }
    }

    /// `/admin/status` `system_card` (no code or URL text).
    pub(crate) fn card_status(&self) -> serde_json::Value {
        self.card.status_json()
    }

    pub(crate) fn firewall(&self) -> Arc<crate::firewall::FirewallProbe> {
        Arc::clone(&self.firewall)
    }

    pub(crate) fn system(
        agents: Arc<AgentStore>,
        card: SystemCardHandle,
        grpc_port: u16,
        remote: crate::net_addrs::RemoteAgents,
    ) -> Self {
        Self::new(
            PairingState::system(),
            Arc::new(SystemPairClock),
            agents,
            card,
            grpc_port,
            remote,
        )
    }

    /// The listener addresses, seeded with `initial` the first time.
    pub(crate) fn binds(&self, initial: &[SocketAddr]) -> Arc<Mutex<Vec<SocketAddr>>> {
        let mut binds = self.binds.lock().unwrap_or_else(|e| e.into_inner());
        if binds.is_empty() {
            binds.extend_from_slice(initial);
        }
        Arc::clone(&self.binds)
    }

    /// The gRPC server records actual listeners here; the configured port alone
    /// cannot establish that a listener exists on the MCP endpoint's address.
    pub(crate) fn grpc_binds(&self) -> Arc<Mutex<Vec<SocketAddr>>> {
        Arc::clone(&self.grpc_binds)
    }

    /// The address to hand out: a Tailscale one if bound, IPv4 first, else the first.
    fn endpoint(binds: &[SocketAddr]) -> Option<SocketAddr> {
        binds
            .iter()
            .filter(|a| !crate::net_addrs::tailnet_addrs(&[a.ip()]).is_empty())
            .min_by_key(|a| a.is_ipv6())
            .or(binds.first())
            .copied()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PairingState> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn show(&self, issued: &IssuedCode) {
        if self.in_panel.load(Ordering::Acquire) {
            return;
        }
        let endpoint = Self::endpoint(&self.binds.lock().unwrap_or_else(|e| e.into_inner()));
        let on_tailnet =
            endpoint.is_some_and(|a| !crate::net_addrs::tailnet_addrs(&[a.ip()]).is_empty());
        // Never wait on the firewall here: use a fresh cached answer, else show
        // the card now and add the warning when the background check finishes.
        let known = on_tailnet.then(|| self.firewall.cached()).flatten();
        let mut card = SystemCard {
            kind: tze_hud_compositor::SystemCardKind::Pairing,
            title: "Pair an agent".to_owned(),
            code: issued.code.clone(),
            mcp_url: endpoint.map(|a| format!("http://{a}/mcp")),
            warning: self.warning(known.as_ref()),
            // Named local identity only, no discovery or lookup in the render loop.
            host: std::env::var("COMPUTERNAME")
                .or_else(|_| std::env::var("HOSTNAME"))
                .ok()
                .filter(|host| !host.trim().is_empty()),
            // Wall-clock deadline, taken at the same moment as the monotonic
            // code expiry; they can drift apart only if the system clock is
            // adjusted within the 5 minutes. The text is a fixed validity, not
            // a countdown (a countdown would redraw every second).
            expires_at_wall_us: Some(self.clock.wall_us() + CODE_TTL.as_micros() as u64),
            ..SystemCard::default()
        };
        card.generation = self.card.set(card.clone());
        self.warn_in_background(card, issued.expires_at, on_tailnet, known.is_none());
    }

    /// The policy read remains background work. Its exact expected-card guard
    /// also rejects a snapshot that expired before the compositor pruned it.
    fn warn_in_background(
        &self,
        card: SystemCard,
        expires_at: Instant,
        on_tailnet: bool,
        unknown: bool,
    ) {
        if on_tailnet && unknown {
            let (probe, handle, clock) = (
                Arc::clone(&self.firewall),
                self.card.clone(),
                Arc::clone(&self.clock),
            );
            std::thread::spawn(move || {
                Self::add_firewall_warning(&probe, &handle, clock.as_ref(), &card, expires_at);
            });
        }
    }

    fn add_firewall_warning(
        probe: &crate::firewall::FirewallProbe,
        handle: &SystemCardHandle,
        clock: &dyn PairClock,
        expected: &SystemCard,
        expires_at: Instant,
    ) {
        let verdict = probe.current();
        if verdict.is_blocked() {
            handle.replace_if_current(expected, |current| {
                if clock.now() > expires_at
                    || current
                        .expires_at_wall_us
                        .is_none_or(|at| at <= clock.wall_us())
                {
                    return None;
                }
                Some(SystemCard {
                    warning: firewall_warning(Some(&verdict)),
                    ..current.clone()
                })
            });
        }
    }

    /// A successful MCP bind may improve the address on an already-open
    /// startup/--pair card. This never issues a code or changes either expiry.
    pub(crate) fn refresh_open_system_card(&self) {
        let state = self.lock();
        let Some(issued) = state.current_at(self.clock.now()) else {
            return;
        };
        if self.in_panel.load(Ordering::Acquire) {
            return;
        }
        let endpoint = {
            let binds = self.binds.lock().unwrap_or_else(|e| e.into_inner());
            Self::endpoint(&binds)
        };
        let Some(endpoint) = endpoint else {
            return;
        };
        let on_tailnet = !crate::net_addrs::tailnet_addrs(&[endpoint.ip()]).is_empty();
        let known = on_tailnet.then(|| self.firewall.cached()).flatten();
        let mut refreshed = None;
        self.card.transform_current(|current| {
            if self.in_panel.load(Ordering::Acquire)
                || state.current_at(self.clock.now()).as_ref() != Some(&issued)
                || current.kind != tze_hud_compositor::SystemCardKind::Pairing
                || current.code != issued.code
                || current
                    .expires_at_wall_us
                    .is_none_or(|at| at <= self.clock.wall_us())
            {
                return None;
            }
            let mut new = current.clone();
            new.mcp_url = Some(format!("http://{endpoint}/mcp"));
            // Keep an in-flight warning for the same address. A new address
            // uses the same cached/background policy as initial presentation.
            if new.mcp_url != current.mcp_url || known.is_some() || !on_tailnet {
                new.warning = self.warning(known.as_ref());
            }
            if new == *current {
                return None;
            }
            refreshed = Some(new.clone());
            Some(new)
        });
        drop(state);
        if let Some(card) = refreshed {
            self.warn_in_background(card, issued.expires_at, on_tailnet, known.is_none());
        }
    }

    /// Remote agents off, else a blocking firewall.
    fn warning(&self, firewall: Option<&crate::firewall::TailnetInbound>) -> Option<String> {
        match self.remote.is_on() {
            true => firewall_warning(firewall),
            false => Some(REMOTE_OFF.to_owned()),
        }
    }

    fn paused_toast(&self) {
        self.card.set(SystemCard::toast(
            "Pairing paused; try again in a minute",
            self.clock.wall_us(),
        ));
    }

    /// Open pairing and show the code. Called at startup with no agents, and
    /// when the owner asks (`--pair`, the pairing chord).
    pub fn open(&self) {
        self.in_panel.store(false, Ordering::Release);
        self.panel_code.store(false, Ordering::Release);
        match self.lock().open_at(self.clock.now()) {
            Opened::Code(issued) => {
                tracing::info!("pairing open; code shown on the HUD");
                self.show(&issued);
            }
            Opened::CoolingDown => {
                tracing::warn!("pairing is cooling down after too many wrong codes");
                self.paused_toast();
            }
        }
    }

    /// Whether a code can be redeemed now.
    #[cfg(any(test, feature = "test-harness"))]
    pub(crate) fn is_open(&self) -> bool {
        self.lock().is_open_at(self.clock.now())
    }

    /// Open pairing for the control panel's Connect card, which shows the
    /// code itself: no system card, now or on a replacement code, while the
    /// card is up. The code cannot grant admin. `None` while cooling down.
    pub(crate) fn open_in_panel(&self) -> Option<IssuedCode> {
        self.in_panel.store(true, Ordering::Release);
        self.panel_code.store(true, Ordering::Release);
        self.card
            .clear_kind(tze_hud_compositor::SystemCardKind::Pairing);
        match self.lock().open_at(self.clock.now()) {
            Opened::Code(issued) => {
                tracing::info!("pairing open; code shown in the control panel");
                Some(issued)
            }
            Opened::CoolingDown => None,
        }
    }

    /// The Connect card is no longer showing the code: a replacement code
    /// (after wrong guesses or a failed save) shows on the system card again.
    /// The copied code stays valid and still cannot grant admin.
    pub(crate) fn leave_panel(&self) {
        self.in_panel.store(false, Ordering::Release);
    }

    /// The owner closed the card showing `code` (its ×): spend that code if
    /// it is still the open one and clear the card. A newer code stays open,
    /// and cooldown and regeneration counts never change.
    pub(crate) fn close_if_current(&self, code: &str) -> bool {
        let mut state = self.lock();
        let open = state
            .open
            .as_ref()
            .is_some_and(|o| o.digits == code.as_bytes());
        if open {
            state.open = None;
            // Under the state lock, so a code issued meanwhile keeps its card.
            self.card
                .clear_kind(tze_hud_compositor::SystemCardKind::Pairing);
            tracing::info!("pairing card closed");
        }
        open
    }

    /// The code that can be redeemed now and how long it has left, or `Err`
    /// with whether pairing is cooling down.
    pub(crate) fn code(&self) -> Result<(String, Duration), bool> {
        let now = self.clock.now();
        let state = self.lock();
        match state.current_at(now) {
            Some(issued) => Ok((
                issued.code,
                issued.expires_at.saturating_duration_since(now),
            )),
            None => Err(state.is_cooling_down_at(now)),
        }
    }

    /// Where agents should connect. Never blocks: an unknown firewall
    /// verdict is checked in the background and shows on a later call.
    pub(crate) fn reach(&self) -> Reach {
        let binds = self.binds.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let mut endpoint =
            Self::endpoint(&binds).unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 9090)));
        let mut tailnet = !crate::net_addrs::tailnet_addrs(&[endpoint.ip()]).is_empty();
        if tailnet && !self.still_local(endpoint) {
            // Tailscale went down after the bind: only this PC can connect,
            // through its loopback listener.
            tailnet = false;
            endpoint = binds
                .iter()
                .find(|a| a.ip().is_loopback())
                .copied()
                .unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], endpoint.port())));
        }
        let firewall = if tailnet {
            let cached = self.firewall.cached();
            if cached.is_none() && !self.probing.swap(true, Ordering::AcqRel) {
                let (probe, probing) = (Arc::clone(&self.firewall), Arc::clone(&self.probing));
                std::thread::spawn(move || {
                    probe.current();
                    probing.store(false, Ordering::Release);
                });
            }
            // While a stale answer is re-checked, keep showing it.
            cached.or_else(|| self.firewall.last())
        } else {
            Some(crate::firewall::TailnetInbound::NotApplicable)
        };
        // Binds are loopback plus tailnet addresses, so a non-loopback IPv6 one is tailnet.
        let other = |a: &SocketAddr| endpoint.is_ipv4() && a.is_ipv6() && !a.ip().is_loopback();
        Reach {
            endpoint,
            tailnet,
            other: binds.iter().copied().find(other).filter(|_| tailnet),
            firewall,
            remote_off: !self.remote.is_on(),
        }
    }

    /// Whether `endpoint` is still on a local interface. Interface lists are
    /// cheap to read, but the panel asks every second, so the answer is
    /// reused for [`ENDPOINT_CHECK_TTL`].
    fn still_local(&self, endpoint: SocketAddr) -> bool {
        let now = Instant::now();
        let mut seen = self.endpoint_seen.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, addr, up)) = *seen
            && addr == endpoint
            && now.saturating_duration_since(at) < ENDPOINT_CHECK_TTL
        {
            return up;
        }
        let up = (self.local_ips)().contains(&endpoint.ip());
        *seen = Some((now, endpoint, up));
        up
    }

    /// Serve `POST /pair`.
    pub fn pair(&self, body: &[u8]) -> Response {
        let bad_request = |hint: &str| {
            Response::operator_error(400, &OperatorError::new(OperatorCode::BadRequest, hint))
        };
        let Ok(req) = serde_json::from_slice::<PairRequest>(body) else {
            return bad_request(r#"send {"agent":"<id>","code":"<6 digits>"} as JSON"#);
        };
        // Checked before the code so a bad id cannot reveal whether the code
        // was right.
        if !valid_agent_id(&req.agent) {
            return bad_request("agent must be 1-32 characters of a-z, 0-9 and -");
        }
        // Checked before the code, so the refused request does not spend it.
        if req.admin && self.panel_code.load(Ordering::Acquire) {
            return Response::operator_error(
                403,
                &OperatorError::new(
                    OperatorCode::NotAdmin,
                    "this code cannot grant admin; pair without it and ask the owner to grant it in the HUD's control panel",
                ),
            );
        }
        let mut state = self.lock();
        let now = self.clock.now();
        match state.attempt_at(now, &req.code) {
            Attempt::Closed => Response::operator_error(
                403,
                &OperatorError::new(
                    OperatorCode::PairingClosed,
                    "press the HUD's pairing chord (default Ctrl+Shift+F10) or run tze_hud --pair, then retry with the new code",
                ),
            ),
            Attempt::Wrong { next } => {
                match next {
                    AfterWrong::Unchanged => {}
                    AfterWrong::Regenerated(issued) => {
                        tracing::warn!("pairing code replaced after too many wrong attempts");
                        self.show(&issued);
                    }
                    AfterWrong::CoolingDown => {
                        tracing::warn!("pairing closed for a cooldown after too many wrong codes");
                        self.card.clear();
                    }
                }
                Response::operator_error(
                    403,
                    &OperatorError::new(
                        OperatorCode::PairCodeInvalid,
                        "wrong code; read the current one off the HUD",
                    ),
                )
            }
            Attempt::Accepted => {
                // The code is spent, so nothing else can redeem it while
                // agents.toml is written without the lock held.
                drop(state);
                match self.redeem(&req) {
                    Ok(psk) => {
                        self.card
                            .clear_kind(tze_hud_compositor::SystemCardKind::Pairing);
                        // The Connect card already says so.
                        if !self.in_panel.load(Ordering::Acquire) {
                            self.card.set(SystemCard::toast(
                                format!("Paired {}", req.agent),
                                self.clock.wall_us(),
                            ));
                        }
                        tracing::info!(agent = %req.agent, admin = req.admin, "agent paired");
                        self.success(&req.agent, &psk)
                    }
                    Err(why) => {
                        tracing::error!(error = %why, "pairing could not save the agent");
                        let issued = self.lock().reopen_after_failure(self.clock.now());
                        self.show(&issued);
                        Response::operator_error(
                            503,
                            &OperatorError::new(
                                OperatorCode::Unavailable,
                                "could not save agents.toml; a new code is on the HUD",
                            ),
                        )
                    }
                }
            }
        }
    }

    /// Persist the new agent (hash only), then swap the live directory.
    fn redeem(&self, req: &PairRequest) -> Result<String, String> {
        let psk = new_psk();
        let mut allow = vec!["*".to_owned()];
        if req.admin {
            allow.push("admin".to_owned());
        }
        self.agents.apply(&AgentChange::Pair {
            agent: req.agent.clone(),
            record: AgentRecord {
                psk_sha256: agents_file::hash_psk_hex(&psk),
                allow,
                paired_at: Some(rfc3339_utc(self.clock.wall_us())),
            },
        })?;
        Ok(psk)
    }

    fn success(&self, agent: &str, psk: &str) -> Response {
        let binds = self.binds.lock().unwrap_or_else(|e| e.into_inner());
        let host =
            Self::endpoint(&binds).unwrap_or_else(|| SocketAddr::from(([127, 0, 0, 1], 9090)));
        let grpc = Self::endpoint(&self.grpc_binds.lock().unwrap_or_else(|e| e.into_inner()));
        Response::json(
            serde_json::json!({
                "agent": agent,
                "psk": psk,
                "mcp": format!("http://{host}/mcp"),
                "grpc": grpc.map(|addr| addr.to_string()),
            })
            .to_string(),
        )
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
    use tze_hud_compositor::SystemCardKind;
    use tze_hud_scene::config::SharedAgents;

    /// A clock the test advances by hand.
    pub(crate) struct TestClock {
        base: Instant,
        offset_ms: AtomicU64,
        wall_offset_ms: AtomicU64,
    }

    impl TestClock {
        pub(crate) fn new() -> Arc<Self> {
            Arc::new(Self {
                base: Instant::now(),
                offset_ms: AtomicU64::new(0),
                wall_offset_ms: AtomicU64::new(0),
            })
        }

        pub(crate) fn advance(&self, by: Duration) {
            self.offset_ms
                .fetch_add(by.as_millis() as u64, Ordering::SeqCst);
            self.wall_offset_ms
                .fetch_add(by.as_millis() as u64, Ordering::SeqCst);
        }

        fn at(&self) -> Instant {
            self.now()
        }
    }

    impl PairClock for TestClock {
        fn now(&self) -> Instant {
            self.base + Duration::from_millis(self.offset_ms.load(Ordering::SeqCst))
        }

        fn wall_us(&self) -> u64 {
            1_000_000 + self.wall_offset_ms.load(Ordering::SeqCst) * 1_000
        }
    }

    /// Codes 111111, 222222,... one per draw.
    fn counting_words() -> impl FnMut() -> u32 + Send {
        let mut n = 0;
        move || {
            n += 1;
            n * 111_111
        }
    }

    fn code_of(opened: Opened) -> String {
        match opened {
            Opened::Code(issued) => issued.code,
            Opened::CoolingDown => panic!("expected a code"),
        }
    }

    #[test]
    fn rejection_sampling_discards_the_biased_tail() {
        let limit = u32::MAX - u32::MAX % CODE_SPACE;
        let mut words = [u32::MAX, limit, limit - 1].into_iter();
        // The first two words fall in the biased tail and are skipped.
        assert_eq!(&sample_code(|| words.next().unwrap()), b"999999");
        assert_eq!(&sample_code(|| 42), b"000042");
    }

    #[test]
    fn code_is_single_use() {
        let clock = TestClock::new();
        let mut state = PairingState::new(counting_words());
        let code = code_of(state.open_at(clock.at()));
        assert!(matches!(
            state.attempt_at(clock.at(), &code),
            Attempt::Accepted
        ));
        assert!(matches!(
            state.attempt_at(clock.at(), &code),
            Attempt::Closed
        ));
    }

    #[test]
    fn code_expires_after_five_minutes() {
        let clock = TestClock::new();
        let mut state = PairingState::new(counting_words());
        let code = code_of(state.open_at(clock.at()));
        clock.advance(CODE_TTL);
        assert!(state.is_open_at(clock.at()), "still valid at exactly 5 min");
        clock.advance(Duration::from_millis(1));
        assert!(matches!(
            state.attempt_at(clock.at(), &code),
            Attempt::Closed
        ));
    }

    #[test]
    fn five_wrong_codes_replace_the_code_and_three_replacements_cool_down() {
        let clock = TestClock::new();
        let mut state = PairingState::new(counting_words());
        let first = code_of(state.open_at(clock.at()));
        let wrong = "000000";
        for _ in 0..MAX_BAD_ATTEMPTS - 1 {
            assert!(matches!(
                state.attempt_at(clock.at(), wrong),
                Attempt::Wrong {
                    next: AfterWrong::Unchanged
                }
            ));
        }
        let Attempt::Wrong {
            next: AfterWrong::Regenerated(second),
        } = state.attempt_at(clock.at(), wrong)
        else {
            panic!("fifth wrong code must regenerate");
        };
        assert_ne!(second.code, first);
        // The old code is dead even though it is correct.
        assert!(matches!(
            state.attempt_at(clock.at(), &first),
            Attempt::Wrong { .. }
        ));
        // The probe above was round two's first wrong code; round two ends in
        // a second replacement and round three in the cooldown.
        for _ in 0..MAX_BAD_ATTEMPTS - 2 {
            assert!(matches!(
                state.attempt_at(clock.at(), wrong),
                Attempt::Wrong {
                    next: AfterWrong::Unchanged
                }
            ));
        }
        assert!(matches!(
            state.attempt_at(clock.at(), wrong),
            Attempt::Wrong {
                next: AfterWrong::Regenerated(_)
            }
        ));
        for _ in 0..MAX_BAD_ATTEMPTS - 1 {
            state.attempt_at(clock.at(), wrong);
        }
        assert!(matches!(
            state.attempt_at(clock.at(), wrong),
            Attempt::Wrong {
                next: AfterWrong::CoolingDown
            }
        ));
        assert!(matches!(
            state.attempt_at(clock.at(), wrong),
            Attempt::Closed
        ));
        assert!(matches!(state.open_at(clock.at()), Opened::CoolingDown));
        clock.advance(COOLDOWN - Duration::from_millis(1));
        assert!(matches!(state.open_at(clock.at()), Opened::CoolingDown));
        clock.advance(Duration::from_millis(1));
        assert!(matches!(state.open_at(clock.at()), Opened::Code(_)));
    }

    // -- Pairing service --------------------------------------------------

    pub(crate) struct Rig {
        pub(crate) pairing: Arc<Pairing>,
        pub(crate) store: Arc<AgentStore>,
        pub(crate) clock: Arc<TestClock>,
        pub(crate) card: SystemCardHandle,
        wakes: Arc<AtomicUsize>,
        pub(crate) agents: SharedAgents,
        path: PathBuf,
        _dir: tempfile::TempDir,
    }

    pub(crate) fn rig() -> Rig {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.toml");
        let clock = TestClock::new();
        let wakes = Arc::new(AtomicUsize::new(0));
        let wake_count = Arc::clone(&wakes);
        let card = SystemCardHandle::new(tze_hud_scene::render_wake::RenderWakeNotifier::new(
            move || {
                wake_count.fetch_add(1, Ordering::SeqCst);
            },
        ));
        let agents = SharedAgents::default();
        let store = Arc::new(AgentStore::open(Some(path.clone()), agents.clone()));
        let pairing = Arc::new(Pairing::new(
            PairingState::new(counting_words()),
            clock.clone(),
            Arc::clone(&store),
            card.clone(),
            50051,
            Default::default(),
        ));
        pairing.binds(&["127.0.0.1:9090".parse().unwrap()]);
        Rig {
            pairing,
            store,
            clock,
            card,
            wakes,
            agents,
            path,
            _dir: dir,
        }
    }

    fn pair_body(agent: &str, code: &str, admin: bool) -> Vec<u8> {
        serde_json::json!({"agent": agent, "code": code, "admin": admin})
            .to_string()
            .into_bytes()
    }

    fn json(resp: &Response) -> serde_json::Value {
        serde_json::from_slice(&resp.body).unwrap()
    }

    fn card_lines(rig: &Rig) -> Option<(SystemCardKind, Vec<String>)> {
        rig.card
            .frame_state(rig.clock.wall_us())
            .model
            .map(|m| (m.kind, m.lines))
    }

    #[test]
    fn firewall_warning_only_when_blocked() {
        use crate::firewall::{BlockReason, TailnetInbound};
        let blocked = TailnetInbound::Blocked {
            reason: BlockReason::NoAllowRule,
            rule: None,
        };
        let warned = firewall_warning(Some(&blocked)).unwrap();
        for part in [
            "Windows Firewall",
            crate::firewall::FIX_HINT,
            "--allow-remote",
        ] {
            assert!(warned.contains(part), "{part}");
        }
        for quiet in [
            TailnetInbound::Allowed { rule: None },
            TailnetInbound::NotApplicable,
            TailnetInbound::Unknown { error: "e".into() },
        ] {
            assert_eq!(firewall_warning(Some(&quiet)), None, "{quiet:?}");
        }
        assert_eq!(firewall_warning(None), None);
    }

    #[test]
    fn a_blocked_tailnet_address_adds_the_warning_to_the_card_without_waiting() {
        use crate::firewall::{BlockReason, FirewallProbe, TailnetInbound};
        {
            let mut background = rig();
            let (wake_tx, wake_rx) = std::sync::mpsc::channel();
            let card = SystemCardHandle::new(tze_hud_scene::render_wake::RenderWakeNotifier::new(
                move || {
                    wake_tx.send(()).unwrap();
                },
            ));
            background.card = card.clone();
            let pairing = Arc::get_mut(&mut background.pairing).unwrap();
            pairing.card = card;
            pairing.firewall = Arc::new(FirewallProbe::new(|| TailnetInbound::Blocked {
                reason: BlockReason::NoAllowRule,
                rule: None,
            }));
            pairing.open();
            let original = background.card.frame_state(background.clock.wall_us());
            *background.pairing.binds.lock().unwrap() = vec!["100.100.1.2:9090".parse().unwrap()];
            background.pairing.refresh_open_system_card();
            // Initial set, refresh and background warning notify after unlock.
            for _ in 0..3 {
                wake_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            }
            let warned = background.card.frame_state(background.clock.wall_us());
            assert_eq!(warned.model.as_ref().unwrap().lines.len(), 4);
            assert_eq!(warned.wake_at_wall_us, original.wake_at_wall_us);
            assert_eq!(
                warned.model.as_ref().unwrap().lines[0],
                original.model.as_ref().unwrap().lines[0]
            );
            // The opposite completion order also works: a warning already in
            // the slot cannot make the only bind update lose a snapshot race.
            *background.pairing.binds.lock().unwrap() = vec!["100.100.1.3:9090".parse().unwrap()];
            background.pairing.refresh_open_system_card();
            let refreshed = background.card.frame_state(background.clock.wall_us());
            assert_eq!(
                refreshed.model.as_ref().unwrap().lines[1],
                "http://100.100.1.3:9090/mcp"
            );
            assert_eq!(refreshed.model.as_ref().unwrap().lines.len(), 4);
            assert_eq!(refreshed.wake_at_wall_us, original.wake_at_wall_us);
        }
        let mut rig = rig();
        // A cached verdict uses the same warning assembly as a background one.
        Arc::get_mut(&mut rig.pairing).unwrap().firewall = Arc::new(FirewallProbe::new(|| {
            TailnetInbound::Allowed { rule: None }
        }));
        rig.pairing.firewall.current();
        rig.pairing.open();
        let original_deadline = rig.card.frame_state(rig.clock.wall_us()).wake_at_wall_us;
        // Complete each policy read only after a newer address, code, card,
        // clear or wall expiry has landed. Joining proves the stale callback
        // finished; no timing sleeps or polling stand in for completion.
        for change in [
            "address",
            "code",
            "toast",
            "clear",
            "wall-expiry",
            "code-expiry",
            "current",
        ] {
            rig.pairing.open();
            let mut expected = None;
            rig.card.transform_current(|card| {
                expected = Some(card.clone());
                None
            });
            let expected = expected.unwrap();
            let (entered_tx, entered_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let release_rx = Mutex::new(release_rx);
            let probe = FirewallProbe::new(move || {
                entered_tx.send(()).unwrap();
                release_rx.lock().unwrap().recv().unwrap();
                TailnetInbound::Blocked {
                    reason: BlockReason::NoAllowRule,
                    rule: None,
                }
            });
            let handle = rig.card.clone();
            let clock = rig.clock.clone();
            let expires_at = rig
                .pairing
                .lock()
                .current_at(rig.clock.now())
                .unwrap()
                .expires_at;
            let completion = std::thread::spawn(move || {
                Pairing::add_firewall_warning(
                    &probe,
                    &handle,
                    clock.as_ref(),
                    &expected,
                    expires_at,
                );
            });
            entered_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            match change {
                "address" => {
                    *rig.pairing.binds.lock().unwrap() = vec!["100.100.1.2:9090".parse().unwrap()];
                    rig.pairing.refresh_open_system_card();
                }
                "code" => rig.pairing.open(),
                "toast" => {
                    rig.card
                        .set(SystemCard::toast("Updated", rig.clock.wall_us()));
                }
                "clear" => rig.card.clear(),
                "wall-expiry" => {
                    rig.clock
                        .wall_offset_ms
                        .fetch_add(CODE_TTL.as_millis() as u64, Ordering::SeqCst);
                }
                "code-expiry" => {
                    rig.clock
                        .offset_ms
                        .fetch_add(CODE_TTL.as_millis() as u64 + 1, Ordering::SeqCst);
                }
                _ => {} // unchanged current card: the warning must land
            }
            let before = rig.card.frame_state(if change == "wall-expiry" {
                0
            } else {
                rig.clock.wall_us()
            });
            let wakes = rig.wakes.load(Ordering::SeqCst);
            release_tx.send(()).unwrap();
            completion.join().unwrap();
            let after = rig.card.frame_state(if change == "wall-expiry" {
                0
            } else {
                rig.clock.wall_us()
            });
            if change == "current" {
                let model = after.model.unwrap();
                assert_eq!(model.lines.len(), 4);
                assert!(model.lines[3].contains(crate::firewall::FIX_HINT));
                assert_eq!(rig.wakes.load(Ordering::SeqCst), wakes + 1);
            } else {
                assert_eq!(after, before, "stale completion {change} restored content");
                assert_eq!(rig.wakes.load(Ordering::SeqCst), wakes);
            }
        }
        assert_eq!(
            original_deadline,
            Some(1_000_000 + CODE_TTL.as_micros() as u64)
        );
    }

    #[test]
    fn the_right_code_pairs_once_and_stores_only_the_hash() {
        let mut rig = rig();
        Arc::get_mut(&mut rig.pairing).unwrap().firewall =
            Arc::new(crate::firewall::FirewallProbe::new(|| {
                crate::firewall::TailnetInbound::Allowed { rule: None }
            }));
        rig.pairing.refresh_open_system_card();
        assert_eq!(rig.wakes.load(Ordering::SeqCst), 0, "closed stays closed");
        rig.pairing.open();
        let issued = rig.pairing.lock().current_at(rig.clock.now()).unwrap();
        let original = rig.card.frame_state(rig.clock.wall_us());
        rig.clock.advance(Duration::from_secs(17));
        rig.pairing.refresh_open_system_card();
        assert_eq!(
            rig.wakes.load(Ordering::SeqCst),
            1,
            "unchanged model does not wake"
        );
        // No policy I/O is needed for this injected successful tailnet bind.
        rig.pairing.firewall.current();
        rig.pairing
            .binds
            .lock()
            .unwrap()
            .push("100.100.1.2:9090".parse().unwrap());
        rig.pairing.refresh_open_system_card();
        let refreshed = rig.card.frame_state(rig.clock.wall_us());
        assert_eq!(refreshed.wake_at_wall_us, original.wake_at_wall_us);
        assert!(rig.pairing.lock().current_at(rig.clock.now()) == Some(issued));
        assert_eq!(rig.wakes.load(Ordering::SeqCst), 2);
        rig.pairing.refresh_open_system_card();
        rig.pairing
            .binds
            .lock()
            .unwrap()
            .push("127.0.0.2:9090".parse().unwrap());
        rig.pairing.refresh_open_system_card();
        assert_eq!(
            rig.wakes.load(Ordering::SeqCst),
            2,
            "same preferred endpoint is quiet"
        );
        let (kind, lines) = card_lines(&rig).expect("card while pairing");
        assert_eq!(kind, SystemCardKind::Pairing);
        assert_eq!(lines[0], "111111");
        assert_eq!(lines[1], "http://100.100.1.2:9090/mcp");

        let ok = rig.pairing.pair(&pair_body("claude", "111111", false));
        assert_eq!(ok.status, 200);
        let body = json(&ok);
        let psk = body["psk"].as_str().unwrap();
        assert_eq!(psk.len(), 64);
        assert_eq!(body["agent"], "claude");
        assert_eq!(body["mcp"], "http://100.100.1.2:9090/mcp");
        assert!(body["grpc"].is_null(), "no gRPC listener has bound yet");
        // A successful MCP bind says nothing about the gRPC sibling. Pairing
        // reports only the listener state supplied by the gRPC server.
        let grpc_binds = rig.pairing.grpc_binds();
        for (bound, expected) in [
            (vec!["127.0.0.1:50051"], "127.0.0.1:50051"),
            (
                vec!["127.0.0.1:50051", "[fd7a:115c:a1e0::1]:50051"],
                "[fd7a:115c:a1e0::1]:50051",
            ),
        ] {
            *grpc_binds.lock().unwrap() = bound.iter().map(|addr| addr.parse().unwrap()).collect();
            assert_eq!(json(&rig.pairing.success("claude", psk))["grpc"], expected);
        }

        // The PSK authenticates; agents.toml holds the hash, not the PSK.
        assert!(rig.agents.load().resolve(psk, "").is_ok());
        let saved = std::fs::read_to_string(&rig.path).unwrap();
        assert!(!saved.contains(psk));
        assert!(saved.contains(&agents_file::hash_psk_hex(psk)));
        assert!(saved.contains("paired_at = \"1970-01-01T00:00:18Z\""));

        // The card is replaced by the toast, and the code is spent.
        let (kind, _) = card_lines(&rig).unwrap();
        assert_eq!(kind, SystemCardKind::Toast);
        let again = rig.pairing.pair(&pair_body("claude", "111111", false));
        assert_eq!(again.status, 403);
        assert!(String::from_utf8_lossy(&again.body).contains("PAIRING_CLOSED"));
        let spent = rig.card.frame_state(rig.clock.wall_us());
        let wakes = rig.wakes.load(Ordering::SeqCst);
        rig.pairing.refresh_open_system_card();
        assert_eq!(rig.card.frame_state(rig.clock.wall_us()), spent);
        assert_eq!(rig.wakes.load(Ordering::SeqCst), wakes);
        rig.pairing.open();
        assert_eq!(
            rig.pairing.code().unwrap().0,
            "222222",
            "refresh consumes no generator draw"
        );
    }

    /// Remote agents off refreshes an open card to say so; on clears it.
    #[test]
    fn remote_agents_off_refreshes_an_open_card() {
        let rig = rig();
        rig.pairing.open();
        let says_off = |rig: &Rig| card_lines(rig).unwrap().1.iter().any(|l| l == REMOTE_OFF);
        for on in [false, true] {
            rig.pairing.remote.set(on);
            rig.pairing.refresh_open_system_card();
            assert_eq!(says_off(&rig), !on);
        }
    }

    #[test]
    fn admin_is_opt_in_and_star_does_not_grant_it() {
        let rig = rig();
        rig.pairing.open();
        let plain = json(&rig.pairing.pair(&pair_body("plain", "111111", false)));
        rig.pairing.open();
        let admin = json(&rig.pairing.pair(&pair_body("boss", "222222", true)));
        let dir = rig.agents.load();
        let plain = dir.resolve(plain["psk"].as_str().unwrap(), "").unwrap();
        let admin = dir.resolve(admin["psk"].as_str().unwrap(), "").unwrap();
        assert!(!plain.is_operator_admin());
        assert!(admin.is_operator_admin());
        let saved = std::fs::read_to_string(&rig.path).unwrap();
        assert!(saved.contains("allow = [\"*\", \"admin\"]"));
    }

    /// The Connect card names the tailnet address only while it is still on
    /// this PC; once Tailscale drops it falls back to the loopback listener.
    #[test]
    fn reach_falls_back_to_loopback_when_the_tailnet_address_is_gone() {
        let mut rig = rig();
        {
            let mut binds = rig.pairing.binds.lock().unwrap();
            binds.clear();
            binds.push("[fd7a:115c:a1e0::7]:9090".parse().unwrap());
            binds.push("100.100.1.2:9090".parse().unwrap());
            binds.push("127.0.0.1:9090".parse().unwrap());
        }
        let pairing = Arc::get_mut(&mut rig.pairing).unwrap();
        pairing.local_ips = || vec!["127.0.0.1".parse().unwrap(), "100.100.1.2".parse().unwrap()];
        let up = rig.pairing.reach();
        assert!(up.tailnet);
        assert_eq!(up.endpoint, "100.100.1.2:9090".parse().unwrap());
        assert_eq!(up.other, Some("[fd7a:115c:a1e0::7]:9090".parse().unwrap()));

        let pairing = Arc::get_mut(&mut rig.pairing).unwrap();
        pairing.local_ips = || vec!["127.0.0.1".parse().unwrap()];
        *pairing.endpoint_seen.lock().unwrap() = None;
        let down = rig.pairing.reach();
        assert!(!down.tailnet && down.other.is_none());
        assert_eq!(down.endpoint, "127.0.0.1:9090".parse().unwrap());
        assert_eq!(
            down.firewall,
            Some(crate::firewall::TailnetInbound::NotApplicable)
        );
    }

    /// A Connect-card code never grants admin, and asking for it does not
    /// spend the code; the next owner `open()` lifts that.
    #[test]
    fn a_panel_code_refuses_admin_without_spending_itself() {
        let rig = rig();
        let code = rig.pairing.open_in_panel().unwrap().code;
        let refused = rig.pairing.pair(&pair_body("boss", &code, true));
        assert_eq!(refused.status, 403);
        assert!(String::from_utf8_lossy(&refused.body).contains("NOT_ADMIN"));
        assert!(rig.pairing.is_open(), "the refusal leaves the code usable");
        let plain = json(&rig.pairing.pair(&pair_body("boss", &code, false)));
        let dir = rig.agents.load();
        assert!(
            !dir.resolve(plain["psk"].as_str().unwrap(), "")
                .unwrap()
                .is_operator_admin()
        );

        rig.pairing.open();
        let code = rig.pairing.code().unwrap().0;
        let admin = json(&rig.pairing.pair(&pair_body("root", &code, true)));
        let dir = rig.agents.load();
        assert!(
            dir.resolve(admin["psk"].as_str().unwrap(), "")
                .unwrap()
                .is_operator_admin()
        );
    }

    /// While the Connect card shows the code the system card stays away,
    /// even for a replacement code; once the card is left a replacement
    /// shows again, and an owner `open()` always shows.
    #[test]
    fn the_system_card_stays_away_only_while_connect_shows_the_code() {
        let rig = rig();
        rig.card
            .set(SystemCard::toast("Updated to 1.2", rig.clock.wall_us()));
        rig.pairing.open_in_panel().unwrap();
        rig.pairing
            .binds
            .lock()
            .unwrap()
            .insert(0, "[::1]:9090".parse().unwrap());
        rig.pairing.refresh_open_system_card();
        assert!(
            matches!(card_lines(&rig), Some((SystemCardKind::Toast, _))),
            "an unrelated toast is left alone"
        );
        let guess = |rig: &Rig| {
            for _ in 0..MAX_BAD_ATTEMPTS {
                rig.pairing.pair(&pair_body("x", "000000", false));
            }
        };
        guess(&rig);
        rig.pairing.refresh_open_system_card();
        assert!(
            !matches!(card_lines(&rig), Some((SystemCardKind::Pairing, _))),
            "the replacement code shows on the Connect card only"
        );
        let replacement = rig.pairing.code().unwrap().0;

        rig.pairing.leave_panel();
        rig.card.clear();
        rig.pairing.refresh_open_system_card();
        assert!(
            card_lines(&rig).is_none(),
            "leaving Connect does not restore a card"
        );
        guess(&rig);
        let (kind, lines) = card_lines(&rig).expect("card after leaving Connect");
        assert_eq!(kind, SystemCardKind::Pairing);
        let shown = rig.pairing.code().unwrap().0;
        assert_ne!(shown, replacement);
        assert!(lines.iter().any(|l| l.contains(&shown)));

        rig.pairing.open_in_panel();
        assert!(
            card_lines(&rig).is_none(),
            "Connect takes the code off the card"
        );
        rig.pairing.open();
        assert!(matches!(
            card_lines(&rig),
            Some((SystemCardKind::Pairing, _))
        ));
    }

    /// Pairing from the Connect card shows no "Paired" toast over the panel,
    /// which already says so.
    #[test]
    fn pairing_from_connect_shows_no_toast() {
        let rig = rig();
        let code = rig.pairing.open_in_panel().unwrap().code;
        assert_eq!(rig.pairing.pair(&pair_body("a", &code, false)).status, 200);
        assert!(card_lines(&rig).is_none());
        rig.pairing.leave_panel();
        rig.pairing.open();
        let code = rig.pairing.code().unwrap().0;
        assert_eq!(rig.pairing.pair(&pair_body("b", &code, false)).status, 200);
        assert!(matches!(card_lines(&rig), Some((SystemCardKind::Toast, _))));
    }

    #[test]
    fn re_pairing_an_id_rotates_its_key() {
        let rig = rig();
        rig.pairing.open();
        let first = json(&rig.pairing.pair(&pair_body("claude", "111111", false)));
        rig.pairing.open();
        let second = json(&rig.pairing.pair(&pair_body("claude", "222222", false)));
        let dir = rig.agents.load();
        assert!(dir.resolve(first["psk"].as_str().unwrap(), "").is_err());
        assert!(dir.resolve(second["psk"].as_str().unwrap(), "").is_ok());
    }

    #[test]
    fn wrong_code_is_rejected_and_pairing_stays_closed_until_asked() {
        let rig = rig();
        // Never opened (agents exist, no --pair): closed.
        let closed = rig.pairing.pair(&pair_body("claude", "111111", false));
        assert_eq!(closed.status, 403);
        assert!(String::from_utf8_lossy(&closed.body).contains("PAIRING_CLOSED"));
        assert!(card_lines(&rig).is_none());

        rig.pairing.open();
        let wrong = rig.pairing.pair(&pair_body("claude", "999999", false));
        assert_eq!(wrong.status, 403);
        assert!(String::from_utf8_lossy(&wrong.body).contains("PAIR_CODE_INVALID"));
        assert!(rig.agents.load().is_empty());
    }

    #[test]
    fn expired_code_is_closed_and_the_card_self_expires() {
        for wall_expiry in [false, true] {
            let rig = rig();
            rig.pairing.open();
            let original = rig.card.frame_state(0);
            rig.pairing
                .binds
                .lock()
                .unwrap()
                .insert(0, "[::1]:9090".parse().unwrap());
            if wall_expiry {
                // The code remains monotonically valid at exact wall expiry.
                rig.clock
                    .wall_offset_ms
                    .store(CODE_TTL.as_millis() as u64, Ordering::SeqCst);
            } else {
                rig.clock
                    .offset_ms
                    .store(CODE_TTL.as_millis() as u64 + 1, Ordering::SeqCst);
            }
            rig.pairing.refresh_open_system_card();
            assert_eq!(
                rig.card.frame_state(0),
                original,
                "refresh before compositor pruning"
            );
            assert_eq!(rig.wakes.load(Ordering::SeqCst), 1);
            if wall_expiry {
                assert!(rig.pairing.is_open());
                assert!(card_lines(&rig).is_none());
                rig.clock.wall_offset_ms.fetch_add(1, Ordering::SeqCst);
                rig.pairing.refresh_open_system_card();
                assert!(card_lines(&rig).is_none());
            } else {
                let resp = rig.pairing.pair(&pair_body("claude", "111111", false));
                assert!(String::from_utf8_lossy(&resp.body).contains("PAIRING_CLOSED"));
                rig.clock
                    .wall_offset_ms
                    .store(CODE_TTL.as_millis() as u64, Ordering::SeqCst);
                assert!(card_lines(&rig).is_none(), "card clears with the code");
            }
        }
    }

    #[test]
    fn replacement_updates_the_card_and_cooldown_clears_it() {
        let rig = rig();
        rig.pairing.open();
        for _ in 0..MAX_BAD_ATTEMPTS {
            rig.pairing.pair(&pair_body("claude", "000000", false));
        }
        rig.pairing
            .binds
            .lock()
            .unwrap()
            .insert(0, "[::1]:9090".parse().unwrap());
        rig.pairing.refresh_open_system_card();
        assert_eq!(card_lines(&rig).unwrap().1[0], "222222");
        assert_eq!(card_lines(&rig).unwrap().1[1], "http://[::1]:9090/mcp");
        for _ in 0..MAX_BAD_ATTEMPTS * 2 {
            rig.pairing.pair(&pair_body("claude", "000000", false));
        }
        assert!(card_lines(&rig).is_none());
        // Opening during the cooldown does not issue a code.
        rig.pairing.open();
        assert_ne!(card_lines(&rig).unwrap().0, SystemCardKind::Pairing);
        rig.pairing.refresh_open_system_card();
        rig.clock.advance(COOLDOWN);
        rig.pairing.refresh_open_system_card();
        assert!(
            !rig.pairing.is_open(),
            "cooldown expiry requires owner reopening"
        );
        assert!(card_lines(&rig).is_none());
        rig.pairing.open();
        assert_eq!(rig.pairing.code().unwrap().0, "444444");
    }

    /// PC-6, PC-10: the MCP Copy appears with a late bind; × closes only the
    /// code it shows and never touches the cooldown counters.
    #[test]
    fn close_spends_only_the_shown_code_and_a_late_bind_adds_mcp_copy() {
        use tze_hud_compositor::SystemCardControl as Control;
        let rig = rig();
        rig.pairing.binds.lock().unwrap().clear();
        rig.pairing.open();
        let generation = || {
            rig.card
                .frame_state(rig.clock.wall_us())
                .generation
                .unwrap()
        };
        assert_eq!(rig.card.copy_text(generation(), Control::Mcp), None);
        *rig.pairing.binds.lock().unwrap() = vec!["100.100.1.2:9090".parse().unwrap()];
        rig.pairing.refresh_open_system_card();
        let url = rig.card.copy_text(generation(), Control::Mcp);
        assert_eq!(url.as_deref(), Some("http://100.100.1.2:9090/mcp"));
        rig.pairing.pair(&pair_body("claude", "000000", false));
        let counters = |s: &PairingState| (s.regenerations, s.cooldown_until);
        let before = counters(&rig.pairing.lock());
        assert!(!rig.pairing.close_if_current("999999"), "another code");
        assert!(rig.pairing.is_open());
        assert!(rig.pairing.close_if_current("111111"));
        assert!(card_lines(&rig).is_none() && !rig.pairing.is_open());
        assert_eq!(counters(&rig.pairing.lock()), before);
        let closed = rig.pairing.pair(&pair_body("claude", "111111", false));
        assert_eq!(closed.status, 403);
        assert!(String::from_utf8_lossy(&closed.body).contains("PAIRING_CLOSED"));
        rig.pairing.open();
        assert_eq!(rig.pairing.code().unwrap().0, "222222");
    }

    #[test]
    fn bad_ids_and_bodies_are_400_and_do_not_burn_attempts() {
        let rig = rig();
        rig.pairing.open();
        for body in [
            pair_body("Claude", "111111", false),
            pair_body("", "111111", false),
            pair_body(&"a".repeat(33), "111111", false),
            pair_body("a_b", "111111", false),
            b"not json".to_vec(),
            br#"{"agent":"a","code":"111111","extra":1}"#.to_vec(),
        ] {
            assert_eq!(rig.pairing.pair(&body).status, 400);
        }
        assert_eq!(
            rig.pairing.pair(&pair_body("a-1", "111111", false)).status,
            200
        );
    }

    #[test]
    fn a_failed_save_keeps_pairing_usable_with_a_new_code() {
        let rig = rig();
        std::fs::create_dir(&rig.path).unwrap(); // agents.toml is a directory
        rig.pairing.open();
        let resp = rig.pairing.pair(&pair_body("claude", "111111", false));
        assert_eq!(resp.status, 503);
        assert!(rig.agents.load().is_empty());
        assert_eq!(card_lines(&rig).unwrap().1[0], "222222");
    }

    #[test]
    fn rfc3339_formats_known_instants() {
        assert_eq!(rfc3339_utc(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339_utc(1_709_210_096_000_000), "2024-02-29T12:34:56Z");
    }

    /// Everything tracing emits in this test process.
    #[derive(Clone, Default)]
    struct LogCapture(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogCapture {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for LogCapture {
        type Writer = Self;

        fn make_writer(&'a self) -> Self {
            self.clone()
        }
    }

    /// A process-global capture, installed once. A per-thread subscriber is
    /// unreliable here: tracing caches callsite interest process-wide, so a
    /// parallel test hitting the same callsite with no subscriber can disable
    /// it for the capturing thread. Global, it also sees every other pairing
    /// test's logs, which only widens the leak check.
    fn global_capture() -> &'static LogCapture {
        static CAPTURE: std::sync::OnceLock<LogCapture> = std::sync::OnceLock::new();
        CAPTURE.get_or_init(|| {
            let log = LogCapture::default();
            tracing::subscriber::set_global_default(
                tracing_subscriber::fmt()
                    .with_writer(log.clone())
                    // Timestamps carry digit runs that can look like a code.
                    .without_time()
                    .json()
                    .with_max_level(tracing::Level::TRACE)
                    .finish(),
            )
            .expect("no other test installs a global subscriber");
            log
        })
    }

    /// Shared test-only snapshot; initializes the existing global collector.
    pub(crate) fn captured_logs() -> Vec<u8> {
        global_capture().0.lock().unwrap().clone()
    }

    #[test]
    fn logs_contain_neither_the_code_nor_the_psk() {
        let log = global_capture();
        let rig = rig();
        rig.pairing.open();
        // Wrong guesses (replacement, then cooldown), a spent code, then a
        // fresh opening that succeeds.
        for _ in 0..MAX_BAD_ATTEMPTS * 3 {
            rig.pairing.pair(&pair_body("claude", "000000", false));
        }
        rig.clock.advance(COOLDOWN);
        rig.pairing.open(); // code 444444
        let ok = json(&rig.pairing.pair(&pair_body("claude", "444444", true)));
        rig.pairing.pair(&pair_body("claude", "444444", true));
        let psk = ok["psk"].as_str().unwrap();
        let logged = String::from_utf8(log.0.lock().unwrap().clone()).unwrap();
        assert!(logged.contains("agent paired"), "capture is live: {logged}");
        for secret in [psk, "111111", "222222", "333333", "444444"] {
            assert!(!logged.contains(secret), "log leaks {secret}");
        }
    }

    #[tokio::test]
    async fn pair_over_http_then_use_the_psk_for_mcp() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let rig = rig();
        let pairing = Arc::new(rig.pairing);
        let shutdown = crate::threads::ShutdownToken::new();
        let config = crate::mcp::McpServerConfig {
            startup: None,
            text_fit: None,
            appearance: None,
            publication_defaults: Default::default(),
            widget_transition_ms: tze_hud_config::tokens::resolve_motion_duration_ms(
                &Default::default(),
                "motion.state.ms",
            ),
            bind_addrs: vec!["127.0.0.1:0".parse().unwrap()],
            late_tailnet_port: None,
            agents: rig.agents.clone(),
            presents: None,
            surfaces: None,
            capture: None,
            restart: None,
            bind_gate: None,
            update: None,
            pairing: Some(Arc::clone(&pairing)),
        };
        let scene = Arc::new(tokio::sync::Mutex::new(
            tze_hud_scene::graph::SceneGraph::new(1920.0, 1080.0),
        ));
        let (_handle, addrs) =
            crate::mcp::start_mcp_http_server(scene, config, shutdown.clone(), None)
                .await
                .unwrap();
        let addr = addrs[0];

        let request = |path: &'static str, bearer: Option<String>, body: String| async move {
            let mut conn = tokio::net::TcpStream::connect(addr).await.unwrap();
            let auth = bearer
                .map(|t| format!("Authorization: Bearer {t}\r\n"))
                .unwrap_or_default();
            let req = format!(
                "POST {path} HTTP/1.0\r\n{auth}Content-Length: {}\r\n\r\n{body}",
                body.len()
            );
            conn.write_all(req.as_bytes()).await.unwrap();
            let mut resp = String::new();
            conn.read_to_string(&mut resp).await.unwrap();
            let (head, body) = resp.split_once("\r\n\r\n").unwrap();
            (head.to_owned(), body.to_owned())
        };
        let pair_json = |code: &str| format!(r#"{{"agent":"claude","code":"{code}"}}"#);

        // Closed before anyone opens it, and no bearer is needed to ask.
        let (head, body) = request("/pair", None, pair_json("111111")).await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        assert!(body.contains("PAIRING_CLOSED"));

        pairing.open();
        let (head, body) = request("/pair", None, pair_json("999999")).await;
        assert!(head.starts_with("HTTP/1.1 403"), "{head}");
        assert!(body.contains("PAIR_CODE_INVALID"));

        let (head, body) = request("/pair", None, pair_json("111111")).await;
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let psk = serde_json::from_str::<serde_json::Value>(&body).unwrap()["psk"]
            .as_str()
            .unwrap()
            .to_owned();

        let list = r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#.to_owned();
        let (_, body) = request("/mcp", Some(psk), list.clone()).await;
        assert!(body.contains("hud_publish"), "{body}");
        let (_, body) = request("/mcp", Some("wrong".into()), list).await;
        assert!(!body.contains("hud_publish"), "{body}");

        let (head, _) = request("/pair", None, pair_json("111111")).await;
        assert!(head.starts_with("HTTP/1.1 403"));
        shutdown.trigger(crate::threads::ShutdownReason::Clean);
    }
}
