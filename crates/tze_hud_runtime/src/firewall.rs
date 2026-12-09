//! Is Windows Firewall blocking inbound traffic to the HUD's tailnet address?
//!
//! The HUD listens on loopback plus its Tailscale addresses (`net_addrs`). A
//! self-connect cannot tell whether remote agents get through: traffic from the
//! host to its own tailnet IP never crosses the inbound filter. So the Windows
//! firewall policy is read through COM (`INetFwPolicy2`, no admin needed) and
//! [`decide`] classifies it. The check runs on demand and is cached for
//! [`CACHE_TTL`]; it is never on the frame path.

pub mod remote;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

/// How long an answer is reused by `/admin/status` and the pairing card.
pub(crate) const CACHE_TTL: Duration = Duration::from_secs(5);

/// Where the owner is pointed for the fix.
pub(crate) const FIX_HINT: &str =
    "run tze_hud.exe --allow-remote with the same --mcp-port/--grpc-port overrides as the HUD";

#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const PROFILE_DOMAIN: u32 = 1;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const PROFILE_PRIVATE: u32 = 2;
#[cfg_attr(not(target_os = "windows"), allow(dead_code))]
pub(crate) const PROFILE_PUBLIC: u32 = 4;

const PROTO_TCP: i32 = 6;
const PROTO_ANY: i32 = 256;

/// One inbound-relevant firewall rule, as read from `INetFwRule`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Rule {
    pub name: String,
    pub enabled: bool,
    pub inbound: bool,
    pub allow: bool,
    /// Profile bitmask the rule applies to.
    pub profiles: u32,
    /// Program path; `None` or empty means any program.
    pub application: Option<String>,
    /// `NET_FW_IP_PROTOCOL` value (6 = TCP, 256 = any).
    pub protocol: i32,
    /// Comma list of ports and ranges; `None`, empty or `*` means any.
    pub local_ports: Option<String>,
    /// Comma list of addresses, CIDRs and ranges; empty or `*` means any.
    pub remote_addresses: String,
    /// Limited to a UWP package or a Windows service, so never tze_hud.
    pub scoped: bool,
}

/// The firewall policy state that matters for inbound decisions.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct FirewallSnapshot {
    /// Profiles whose firewall is on.
    pub enabled: u32,
    /// Profiles whose default inbound action is Block.
    pub default_block: u32,
    /// Profiles currently in effect on this machine.
    pub current: u32,
    pub rules: Vec<Rule>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum TailnetInbound {
    /// `rule` is the first admitting rule in port order; `None` when the
    /// firewall does not filter (off, or inbound defaults to allow).
    Allowed {
        rule: Option<String>,
    },
    Blocked {
        reason: BlockReason,
        rule: Option<String>,
    },
    Unknown {
        error: String,
    },
    NotApplicable,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BlockReason {
    BlockRule,
    NoAllowRule,
}

impl TailnetInbound {
    pub(crate) fn is_blocked(&self) -> bool {
        matches!(self, Self::Blocked { .. })
    }

    /// The `tailnet_inbound` object of `/admin/status`.
    pub(crate) fn to_json(&self) -> Value {
        match self {
            Self::Allowed { rule } => json!({"state": "allowed", "rule": rule}),
            Self::NotApplicable => json!({"state": "not_applicable"}),
            Self::Unknown { error } => json!({"state": "unknown", "error": error}),
            Self::Blocked { reason, rule } => json!({
                "state": "blocked",
                "reason": match reason {
                    BlockReason::BlockRule => "block_rule",
                    BlockReason::NoAllowRule => "no_allow_rule",
                },
                "rule": rule,
                "fix": FIX_HINT,
            }),
        }
    }
}

/// Classify tailnet inbound reachability for this program and its ports.
///
/// Windows rule precedence: a matching block rule wins over any allow rule.
/// Only rules on a profile that is both active and enabled count; package- and
/// service-scoped rules never apply to tze_hud. `tailnet_bound`
/// false (nothing listens on a tailnet address) is `NotApplicable`; a failed
/// snapshot read is `Unknown`.
pub(crate) fn decide(
    tailnet_bound: bool,
    snapshot: &Result<FirewallSnapshot, String>,
    exe: &Path,
    ports: &[u16],
) -> TailnetInbound {
    if !tailnet_bound {
        return TailnetInbound::NotApplicable;
    }
    let snap = match snapshot {
        Ok(s) => s,
        Err(error) => {
            return TailnetInbound::Unknown {
                error: error.clone(),
            };
        }
    };
    let active = snap.current & snap.enabled;
    if active == 0 {
        return TailnetInbound::Allowed { rule: None };
    }
    let exe = normalize_path(&exe.to_string_lossy());
    let applicable = |r: &&Rule| r.enabled && r.inbound && !r.scoped && r.profiles & active != 0;
    let proto_ok = |r: &Rule| r.protocol == PROTO_TCP || r.protocol == PROTO_ANY;
    let app_ok = |r: &Rule| {
        r.application
            .as_deref()
            .is_none_or(|a| a.is_empty() || normalize_path(&expand_env(a, &env_lookup)) == exe)
    };
    // A block rule applies if it hits any of our ports.
    let blocks_a_port = |r: &Rule| {
        let spec = r.local_ports.as_deref().unwrap_or("*");
        ports.is_empty() || ports.iter().any(|p| port_in(spec, *p))
    };

    let candidates = snap.rules.iter().filter(applicable).filter(|r| proto_ok(r));
    if let Some(r) = candidates.clone().find(|r| {
        !r.allow && app_ok(r) && blocks_a_port(r) && remote_hits(&r.remote_addresses, false)
    }) {
        return TailnetInbound::Blocked {
            reason: BlockReason::BlockRule,
            rule: Some(r.name.clone()),
        };
    }
    // Coverage is per port across the union of allow rules, so one rule per
    // port (the common setup) is enough. Block rules above stay any-match.
    let allows = || {
        candidates
            .clone()
            .filter(|r| r.allow && app_ok(r) && remote_hits(&r.remote_addresses, true))
    };
    let admitting: Option<Vec<&Rule>> = if ports.is_empty() {
        allows().next().map(|r| vec![r])
    } else {
        ports
            .iter()
            .map(|p| allows().find(|r| port_in(r.local_ports.as_deref().unwrap_or("*"), *p)))
            .collect()
    };
    if let Some(first) = admitting.as_ref().and_then(|rules| rules.first()) {
        return TailnetInbound::Allowed {
            rule: Some(first.name.clone()),
        };
    }
    if snap.default_block & active != 0 {
        return TailnetInbound::Blocked {
            reason: BlockReason::NoAllowRule,
            rule: None,
        };
    }
    TailnetInbound::Allowed { rule: None }
}

/// Expand `%VAR%` references (rule paths such as `%ProgramFiles%\\x.exe`);
/// unknown variables are left as written.
fn expand_env(s: &str, lookup: &dyn Fn(&str) -> Option<String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after
            .find('%')
            .and_then(|end| lookup(&after[..end]).map(|v| (end, v)))
        {
            Some((end, value)) => {
                out.push_str(&value);
                rest = &after[end + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn env_lookup(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// The MCP port once this host has a Tailscale address, whether or not the
/// tailnet listeners have rebound yet (binds lag a switch to on).
fn probe_target(binds: &[SocketAddr], ips: &[IpAddr]) -> Option<u16> {
    let up = !crate::net_addrs::tailnet_addrs(ips).is_empty();
    binds.first().map(SocketAddr::port).filter(|_| up)
}

/// Ports to check: `mcp` and `extra`, without 0 (disabled) or duplicates.
fn probe_ports(mcp: u16, extra: &[u16]) -> Vec<u16> {
    let mut ports: Vec<u16> = std::iter::once(mcp).chain(extra.iter().copied()).collect();
    ports.retain(|p| *p != 0);
    ports.sort_unstable();
    ports.dedup();
    ports
}

fn normalize_path(p: &str) -> String {
    p.trim_start_matches(r"\\?\")
        .replace('/', "\\")
        .to_ascii_lowercase()
}

/// Whether `port` is in a firewall port spec (`80,8000-9000`, `*`, empty).
/// Keyword specs such as `RPC` match nothing.
fn port_in(spec: &str, port: u16) -> bool {
    let spec = spec.trim();
    if spec.is_empty() || spec == "*" {
        return true;
    }
    spec.split(',').any(|part| {
        let part = part.trim();
        match part.split_once('-') {
            Some((a, b)) => matches!(
                (a.trim().parse::<u16>(), b.trim().parse::<u16>()),
                (Ok(a), Ok(b)) if a <= port && port <= b
            ),
            None => part.parse::<u16>().is_ok_and(|p| p == port),
        }
    })
}

/// Tailscale ranges as `(is_v6, lo, hi)`.
const TAILNET: [(bool, u128, u128); 2] = [
    (false, 0x6440_0000, 0x647F_FFFF),
    (
        true,
        0xfd7a_115c_a1e0_0000_0000_0000_0000_0000,
        0xfd7a_115c_a1e0_ffff_ffff_ffff_ffff_ffff,
    ),
];

fn ip_bits(ip: IpAddr) -> (bool, u128) {
    match ip {
        IpAddr::V4(v) => (false, u32::from(v) as u128),
        IpAddr::V6(v) => (true, u128::from(v)),
    }
}

/// One `RemoteAddresses` entry as `(is_v6, lo, hi)`; `None` for keywords such
/// as `LocalSubnet` and anything unparseable.
fn parse_remote(entry: &str) -> Option<(bool, u128, u128)> {
    let entry = entry.trim();
    if let Some((a, b)) = entry.split_once('-') {
        let (v6, lo) = ip_bits(a.trim().parse().ok()?);
        let (v6b, hi) = ip_bits(b.trim().parse().ok()?);
        return (v6 == v6b).then_some((v6, lo, hi));
    }
    if let Some((ip, mask)) = entry.split_once('/') {
        let (v6, base) = ip_bits(ip.trim().parse().ok()?);
        let width: u32 = if v6 { 128 } else { 32 };
        let full = if v6 { u128::MAX } else { u32::MAX as u128 };
        let host_bits = match mask.trim().parse::<u32>() {
            Ok(prefix) if prefix <= width => width - prefix,
            _ => {
                let (mv6, m) = ip_bits(mask.trim().parse().ok()?);
                if mv6 != v6 {
                    return None;
                }
                (m & full).count_zeros() - (128 - width)
            }
        };
        let host = if host_bits >= 128 {
            u128::MAX
        } else {
            (1u128 << host_bits) - 1
        };
        let lo = base & full & !host;
        return Some((v6, lo, lo | host));
    }
    let (v6, bits) = ip_bits(entry.parse().ok()?);
    Some((v6, bits, bits))
}

/// Does a `RemoteAddresses` list reach the tailnet? `cover` (allow rules) needs
/// a whole tailnet range inside it; otherwise (block rules) any overlap counts.
fn remote_hits(spec: &str, cover: bool) -> bool {
    let spec = spec.trim();
    if spec.is_empty() || spec == "*" || spec.eq_ignore_ascii_case("any") {
        return true;
    }
    spec.split(',')
        .filter_map(parse_remote)
        .any(|(v6, lo, hi)| {
            TAILNET.iter().any(|&(tv6, tlo, thi)| {
                tv6 == v6
                    && if cover {
                        lo <= tlo && hi >= thi
                    } else {
                        lo <= thi && hi >= tlo
                    }
            })
        })
}

/// Reads the policy and decides, with a short cache. Cheap to share.
pub(crate) struct FirewallProbe {
    eval: Box<dyn Fn() -> TailnetInbound + Send + Sync>,
    cache: Mutex<Option<(Instant, TailnetInbound)>>,
    /// Bumped by [`Self::forget`]: an evaluation it overlapped is not cached.
    epoch: std::sync::atomic::AtomicU64,
}

impl FirewallProbe {
    pub(crate) fn new(eval: impl Fn() -> TailnetInbound + Send + Sync + 'static) -> Self {
        Self {
            eval: Box::new(eval),
            cache: Mutex::new(None),
            epoch: Default::default(),
        }
    }

    /// The real probe for the MCP port in `binds`, with `extra_ports` (e.g.
    /// the gRPC port) checked alongside; see [`probe_target`].
    pub(crate) fn system(
        binds: Arc<Mutex<Vec<SocketAddr>>>,
        remote: crate::net_addrs::RemoteAgents,
        extra_ports: Vec<u16>,
    ) -> Self {
        Self::new(move || {
            let binds = binds.lock().unwrap_or_else(|e| e.into_inner()).clone();
            let on = cfg!(target_os = "windows") && remote.is_on();
            let target = || probe_target(&binds, &crate::net_addrs::local_ips());
            let Some(mcp) = on.then(target).flatten() else {
                return TailnetInbound::NotApplicable;
            };
            let exe = std::env::current_exe().unwrap_or_else(|_| PathBuf::from("tze_hud.exe"));
            decide(
                true,
                &read_snapshot(),
                &exe,
                &probe_ports(mcp, &extra_ports),
            )
        })
    }

    /// A fresh cached answer, if any. Never blocks.
    pub(crate) fn cached(&self) -> Option<TailnetInbound> {
        self.cached_with_clock(Instant::now)
    }

    fn cached_with_clock(&self, now: impl Fn() -> Instant) -> Option<TailnetInbound> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache
            .as_ref()
            .filter(|(at, _)| now().saturating_duration_since(*at) < CACHE_TTL)
            .map(|(_, v)| v.clone())
    }

    /// Drop the cached answer, so the next check reads the firewall again
    /// (after the HUD changed its rules).
    pub(crate) fn forget(&self) {
        self.epoch.fetch_add(1, std::sync::atomic::Ordering::AcqRel);
        *self.cache.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    /// The last answer however old, for showing while a fresh one is
    /// checked. Never blocks.
    pub(crate) fn last(&self) -> Option<TailnetInbound> {
        let cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        cache.as_ref().map(|(_, v)| v.clone())
    }

    /// The cached answer or a fresh evaluation. Blocks on a cache miss (COM
    /// enumeration can take a while): call from a blocking context.
    pub(crate) fn current(&self) -> TailnetInbound {
        self.current_with_clock(Instant::now)
    }

    fn current_with_clock(&self, now: impl Fn() -> Instant) -> TailnetInbound {
        if let Some(v) = self.cached_with_clock(&now) {
            return v;
        }
        let epoch = self.epoch.load(std::sync::atomic::Ordering::Acquire);
        let v = (self.eval)();
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if self.epoch.load(std::sync::atomic::Ordering::Acquire) == epoch {
            *cache = Some((now(), v.clone()));
        }
        v
    }
}

#[cfg(not(target_os = "windows"))]
fn read_snapshot() -> Result<FirewallSnapshot, String> {
    Err("Windows Firewall is not available on this platform".to_owned())
}

#[cfg(target_os = "windows")]
fn read_snapshot() -> Result<FirewallSnapshot, String> {
    // COM init is per thread; use a private one so the caller's apartment
    // (winit, tokio workers) is never touched.
    std::thread::spawn(win::read_snapshot)
        .join()
        .unwrap_or_else(|_| Err("firewall reader panicked".to_owned()))
}

// Keep assembly shared with the regression test: a partial policy must never
// reach `decide` as a successful snapshot.
#[cfg(any(target_os = "windows", test))]
mod diagnostic {
    use super::{FirewallSnapshot, Rule};

    pub(super) trait RuleReader {
        fn name(&self) -> Result<String, String>;
        fn enabled(&self) -> Result<bool, String>;
        fn inbound(&self) -> Result<bool, String>;
        fn allow(&self) -> Result<bool, String>;
        fn profiles(&self) -> Result<u32, String>;
        fn application(&self) -> Result<String, String>;
        fn protocol(&self) -> Result<i32, String>;
        fn local_ports(&self) -> Result<String, String>;
        fn remote_addresses(&self) -> Result<String, String>;
        fn service_name(&self) -> Result<String, String>;
        fn package_id(&self) -> Result<String, String>;
    }

    pub(super) fn snapshot<R: RuleReader>(
        mut snapshot: FirewallSnapshot,
        mut next: impl FnMut() -> Result<Option<R>, String>,
    ) -> Result<FirewallSnapshot, String> {
        while let Some(rule) = next()? {
            let protocol = rule.protocol()?;
            // Windows only defines LocalPorts for TCP and UDP. In particular,
            // ANY and ICMP rules may legitimately reject that getter.
            let local_ports = if protocol == 6 || protocol == 17 {
                Some(rule.local_ports()?).filter(|s| !s.is_empty())
            } else {
                None
            };
            snapshot.rules.push(Rule {
                name: rule.name()?,
                enabled: rule.enabled()?,
                inbound: rule.inbound()?,
                allow: rule.allow()?,
                profiles: rule.profiles()?,
                application: Some(rule.application()?).filter(|s| !s.is_empty()),
                protocol,
                local_ports,
                remote_addresses: rule.remote_addresses()?,
                scoped: {
                    let (service, package) = (rule.service_name()?, rule.package_id()?);
                    !service.is_empty() || !package.is_empty()
                },
            });
        }
        Ok(snapshot)
    }

    pub(super) fn next<R>(
        status: i32,
        fetched: u32,
        read: impl FnOnce() -> Result<R, String>,
    ) -> Result<Option<R>, String> {
        match (status, fetched) {
            (1, 0) => Ok(None),         // S_FALSE: normal exhaustion of a one-item read.
            (0, 1) => read().map(Some), // S_OK: exactly one yielded rule.
            _ => Err(format!(
                "incomplete firewall enumeration (HRESULT 0x{:08X}, fetched {fetched})",
                status as u32
            )),
        }
    }

    pub(super) fn interface<T, R>(
        dispatch: bool,
        borrow: impl FnOnce() -> Option<T>,
        cast: impl FnOnce(T) -> Result<R, String>,
    ) -> Result<R, String> {
        if !dispatch {
            return Err("unexpected firewall enumeration variant".into());
        }
        cast(borrow().ok_or("null firewall rule interface")?)
    }
}

#[cfg(target_os = "windows")]
mod win {
    use super::{FirewallSnapshot, PROFILE_DOMAIN, PROFILE_PRIVATE, PROFILE_PUBLIC, diagnostic};
    use windows::Win32::NetworkManagement::WindowsFirewall::{
        INetFwPolicy2, INetFwRule3, NET_FW_ACTION_ALLOW, NET_FW_ACTION_BLOCK, NET_FW_PROFILE_TYPE2,
        NET_FW_RULE_DIR_IN, NetFwPolicy2,
    };
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::System::Ole::IEnumVARIANT;
    use windows::Win32::System::Variant::VT_DISPATCH;
    use windows::core::{Interface, VARIANT};

    struct Com;
    impl Drop for Com {
        fn drop(&mut self) {
            // SAFETY: paired with the successful CoInitializeEx below.
            unsafe { CoUninitialize() }
        }
    }

    pub(super) fn read_snapshot() -> Result<FirewallSnapshot, String> {
        // SAFETY: plain COM calls on this thread; every interface is released
        // (dropped) before CoUninitialize because `_com` outlives them.
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED)
                .ok()
                .map_err(|e| format!("CoInitializeEx: {e}"))?;
            let _com = Com;
            read()
        }
    }

    fn failure(context: &str, error: windows::core::Error) -> String {
        format!("{context}: HRESULT 0x{:08X}", error.code().0 as u32)
    }

    unsafe fn read() -> Result<FirewallSnapshot, String> {
        let policy: INetFwPolicy2 = unsafe {
            CoCreateInstance(&NetFwPolicy2, None, CLSCTX_INPROC_SERVER)
                .map_err(|e| failure("INetFwPolicy2", e))?
        };
        let mut snap = FirewallSnapshot {
            current: unsafe { policy.CurrentProfileTypes() }
                .map_err(|e| failure("CurrentProfileTypes", e))? as u32,
            ..Default::default()
        };
        for bit in [PROFILE_DOMAIN, PROFILE_PRIVATE, PROFILE_PUBLIC] {
            let profile = NET_FW_PROFILE_TYPE2(bit as i32);
            if unsafe { policy.get_FirewallEnabled(profile) }
                .map_err(|e| failure("FirewallEnabled", e))?
                .as_bool()
            {
                snap.enabled |= bit;
            }
            if unsafe { policy.get_DefaultInboundAction(profile) }
                .map_err(|e| failure("DefaultInboundAction", e))?
                == NET_FW_ACTION_BLOCK
            {
                snap.default_block |= bit;
            }
        }
        let enumerator: IEnumVARIANT = unsafe { policy.Rules().and_then(|r| r._NewEnum()) }
            .and_then(|e| e.cast())
            .map_err(|e| failure("firewall rule enumeration", e))?;
        diagnostic::snapshot(snap, || {
            let mut item = [VARIANT::default()];
            let mut fetched = 0u32;
            // SAFETY: one-element buffer; `fetched` is a live local.
            let status = unsafe { enumerator.Next(&mut item, &mut fetched) };
            diagnostic::next(status.0, fetched, || unsafe { rule_of(&item[0]) })
        })
    }

    unsafe fn rule_of(v: &VARIANT) -> Result<INetFwRule3, String> {
        let raw = v.as_raw();
        // SAFETY: the union member is read only after checking `vt`; the pointer
        // is borrowed from the VARIANT, which outlives this call.
        unsafe {
            let inner = &raw.Anonymous.Anonymous;
            diagnostic::interface(
                inner.vt == VT_DISPATCH.0,
                || windows::core::IUnknown::from_raw_borrowed(&inner.Anonymous.pdispVal),
                |punk| {
                    punk.cast()
                        .map_err(|e| failure("firewall rule interface", e))
                },
            )
        }
    }

    // SAFETY: each getter reads a live, owned COM rule on the reader thread.
    impl diagnostic::RuleReader for INetFwRule3 {
        fn name(&self) -> Result<String, String> {
            unsafe { self.Name() }
                .map(|s| s.to_string())
                .map_err(|e| failure("Name", e))
        }
        fn enabled(&self) -> Result<bool, String> {
            unsafe { self.Enabled() }
                .map(|v| v.as_bool())
                .map_err(|e| failure("Enabled", e))
        }
        fn inbound(&self) -> Result<bool, String> {
            unsafe { self.Direction() }
                .map(|v| v == NET_FW_RULE_DIR_IN)
                .map_err(|e| failure("Direction", e))
        }
        fn allow(&self) -> Result<bool, String> {
            unsafe { self.Action() }
                .map(|v| v == NET_FW_ACTION_ALLOW)
                .map_err(|e| failure("Action", e))
        }
        fn profiles(&self) -> Result<u32, String> {
            unsafe { self.Profiles() }
                .map(|v| v as u32)
                .map_err(|e| failure("Profiles", e))
        }
        fn application(&self) -> Result<String, String> {
            unsafe { self.ApplicationName() }
                .map(|s| s.to_string())
                .map_err(|e| failure("ApplicationName", e))
        }
        fn protocol(&self) -> Result<i32, String> {
            unsafe { self.Protocol() }.map_err(|e| failure("Protocol", e))
        }
        fn local_ports(&self) -> Result<String, String> {
            unsafe { self.LocalPorts() }
                .map(|s| s.to_string())
                .map_err(|e| failure("LocalPorts", e))
        }
        fn remote_addresses(&self) -> Result<String, String> {
            unsafe { self.RemoteAddresses() }
                .map(|s| s.to_string())
                .map_err(|e| failure("RemoteAddresses", e))
        }
        fn service_name(&self) -> Result<String, String> {
            unsafe { self.ServiceName() }
                .map(|s| s.to_string())
                .map_err(|e| failure("ServiceName", e))
        }
        fn package_id(&self) -> Result<String, String> {
            unsafe { self.LocalAppPackageId() }
                .map(|s| s.to_string())
                .map_err(|e| failure("LocalAppPackageId", e))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `NET_FW_PROFILE2_ALL`.
    const PROFILE_ALL: u32 = 0x7FFF_FFFF;
    const EXE: &str = r"C:\Program Files\tze_hud\tze_hud.exe";
    const PORTS: &[u16] = &[9090, 50051];

    fn rule(name: &str, allow: bool) -> Rule {
        Rule {
            name: name.into(),
            enabled: true,
            inbound: true,
            allow,
            profiles: PROFILE_ALL,
            application: None,
            protocol: PROTO_ANY,
            local_ports: None,
            remote_addresses: "*".into(),
            scoped: false,
        }
    }

    fn allowed(rule: Option<&str>) -> TailnetInbound {
        TailnetInbound::Allowed {
            rule: rule.map(Into::into),
        }
    }

    fn program(mut r: Rule) -> Rule {
        r.application = Some(EXE.to_ascii_uppercase());
        r
    }

    fn ports(mut r: Rule, spec: &str) -> Rule {
        r.local_ports = Some(spec.into());
        r.protocol = PROTO_TCP;
        r
    }

    /// Public profile active, firewall on, default inbound Block.
    fn snap(rules: Vec<Rule>) -> FirewallSnapshot {
        FirewallSnapshot {
            enabled: PROFILE_PUBLIC,
            default_block: PROFILE_PUBLIC,
            current: PROFILE_PUBLIC,
            rules,
        }
    }

    fn run(s: FirewallSnapshot) -> TailnetInbound {
        decide(true, &Ok(s), Path::new(EXE), PORTS)
    }

    fn blocked_by(name: &str) -> TailnetInbound {
        TailnetInbound::Blocked {
            reason: BlockReason::BlockRule,
            rule: Some(name.into()),
        }
    }

    #[test]
    fn block_rule_beats_allow_rule() {
        let s = snap(vec![
            program(rule("allow-exe", true)),
            program(rule("deny-exe", false)),
        ]);
        assert_eq!(run(s), blocked_by("deny-exe"));
    }

    #[test]
    fn program_allow_rule_allows_case_insensitively() {
        assert_eq!(
            run(snap(vec![program(rule("exe", true))])),
            allowed(Some("exe"))
        );
    }

    #[test]
    fn port_allow_rule_allows_only_when_all_our_ports_are_covered() {
        let all = ports(rule("ports", true), "9090,50000-50100");
        assert_eq!(run(snap(vec![all])), allowed(Some("ports")));
        let some = ports(rule("one-port", true), "9090");
        assert!(run(snap(vec![some])).is_blocked());
    }

    #[test]
    fn allow_rule_for_other_remote_addresses_does_not_count() {
        let mut lan = program(rule("lan-only", true));
        lan.remote_addresses = "192.168.0.0/16,LocalSubnet".into();
        assert!(run(snap(vec![lan])).is_blocked());
        let mut tail = program(rule("tailnet", true));
        tail.remote_addresses = "100.64.0.0/255.192.0.0".into();
        assert_eq!(run(snap(vec![tail])), allowed(Some("tailnet")));
        let mut narrow = program(rule("one-peer", true));
        narrow.remote_addresses = "100.100.1.1".into();
        assert!(run(snap(vec![narrow])).is_blocked());
    }

    #[test]
    fn no_rule_with_default_block_is_blocked_and_default_allow_is_not() {
        assert_eq!(
            run(snap(vec![])),
            TailnetInbound::Blocked {
                reason: BlockReason::NoAllowRule,
                rule: None
            }
        );
        let mut open = snap(vec![]);
        open.default_block = 0;
        assert_eq!(run(open), allowed(None));
    }

    #[test]
    fn disabled_firewall_allows_even_with_a_block_rule() {
        let mut s = snap(vec![program(rule("deny-exe", false))]);
        s.enabled = 0;
        assert_eq!(run(s), allowed(None));
    }

    #[test]
    fn rules_on_inactive_profiles_and_disabled_rules_are_ignored() {
        let mut deny = program(rule("deny-private", false));
        deny.profiles = PROFILE_PRIVATE;
        let mut allow = program(rule("allow-private", true));
        allow.profiles = PROFILE_PRIVATE;
        let mut off = program(rule("deny-off", false));
        off.enabled = false;
        // Public is active: the private block rule and disabled rule do not
        // apply, and the private allow rule does not help either.
        let s = snap(vec![deny.clone(), allow.clone(), off]);
        assert_eq!(
            run(s),
            TailnetInbound::Blocked {
                reason: BlockReason::NoAllowRule,
                rule: None
            }
        );
        let mut private_active = snap(vec![deny]);
        private_active.current = PROFILE_PRIVATE;
        private_active.enabled = PROFILE_PRIVATE;
        assert_eq!(run(private_active), blocked_by("deny-private"));
    }

    #[test]
    fn one_allow_rule_per_port_covers_all_ports() {
        let split = vec![
            ports(rule("mcp", true), "9090"),
            ports(rule("grpc", true), "50051"),
        ];
        assert_eq!(run(snap(split)), allowed(Some("mcp")));
        // Both ports must be covered by some rule.
        assert!(run(snap(vec![ports(rule("mcp", true), "9090")])).is_blocked());
    }

    #[test]
    fn package_and_service_scoped_rules_never_apply() {
        let scoped = |mut r: Rule| {
            r.scoped = true;
            r
        };
        // UWP package and `*` service allow rules with no program do not cover us.
        let uwp = scoped(rule("Teams", true));
        let service = scoped(ports(rule("svc", true), "9090,50051"));
        assert!(run(snap(vec![uwp.clone(), service])).is_blocked());
        // Nor does a scoped block rule stop a program rule; the admitting rule
        // is the first one in port order.
        let s = snap(vec![
            scoped(rule("deny-pkg", false)),
            uwp,
            ports(rule("grpc", true), "50051"),
            ports(rule("both", true), "9090,50051"),
        ]);
        assert_eq!(run(s), allowed(Some("both")));
    }

    #[test]
    fn rule_paths_expand_environment_variables() {
        let lookup = |k: &str| (k == "ProgramFiles").then(|| r"C:\Program Files".to_owned());
        assert_eq!(
            expand_env(r"%ProgramFiles%\tze_hud\tze_hud.exe", &lookup),
            EXE
        );
        assert_eq!(expand_env("100%", &lookup), "100%");
        assert_eq!(expand_env(r"%Nope%\x", &lookup), r"%Nope%\x");
    }

    /// Just switched on, only loopback is bound yet: the probe still checks
    /// the MCP port once this host has a Tailscale address.
    #[test]
    fn probe_targets_the_mcp_port_before_the_tailnet_rebind() {
        let loopback: SocketAddr = "127.0.0.1:9090".parse().unwrap();
        let tailscale = ["100.100.1.2".parse().unwrap()];
        assert_eq!(probe_target(&[loopback], &tailscale), Some(9090));
        assert_eq!(probe_target(&[loopback], &[loopback.ip()]), None);
        assert_eq!(probe_target(&[], &tailscale), None);
    }

    #[test]
    fn probe_ports_drop_zero_and_duplicates() {
        assert_eq!(probe_ports(9290, &[50051, 0, 9290]), vec![9290, 50051]);
    }

    #[test]
    fn com_error_is_unknown() {
        let got = decide(true, &Err("E_ACCESSDENIED".into()), Path::new(EXE), PORTS);
        assert_eq!(
            got,
            TailnetInbound::Unknown {
                error: "E_ACCESSDENIED".into()
            }
        );

        struct Reading {
            rule: Rule,
            failure: Option<&'static str>,
        }
        impl Reading {
            fn get<T>(&self, property: &str, value: T) -> Result<T, String> {
                if self.failure == Some(property) {
                    Err(format!("{property}: HRESULT 0x80070005"))
                } else {
                    Ok(value)
                }
            }
        }
        impl diagnostic::RuleReader for Reading {
            fn name(&self) -> Result<String, String> {
                self.get("Name", self.rule.name.clone())
            }
            fn enabled(&self) -> Result<bool, String> {
                self.get("Enabled", self.rule.enabled)
            }
            fn inbound(&self) -> Result<bool, String> {
                self.get("Direction", self.rule.inbound)
            }
            fn allow(&self) -> Result<bool, String> {
                self.get("Action", self.rule.allow)
            }
            fn profiles(&self) -> Result<u32, String> {
                self.get("Profiles", self.rule.profiles)
            }
            fn application(&self) -> Result<String, String> {
                self.get(
                    "ApplicationName",
                    self.rule.application.clone().unwrap_or_default(),
                )
            }
            fn protocol(&self) -> Result<i32, String> {
                self.get("Protocol", self.rule.protocol)
            }
            fn local_ports(&self) -> Result<String, String> {
                self.get(
                    "LocalPorts",
                    self.rule.local_ports.clone().unwrap_or_default(),
                )
            }
            fn remote_addresses(&self) -> Result<String, String> {
                self.get("RemoteAddresses", self.rule.remote_addresses.clone())
            }
            fn service_name(&self) -> Result<String, String> {
                let service = self.rule.name.strip_prefix("svc:").unwrap_or_default();
                self.get("ServiceName", service.into())
            }
            fn package_id(&self) -> Result<String, String> {
                self.get(
                    "LocalAppPackageId",
                    if self.rule.scoped { "pkg" } else { "" }.into(),
                )
            }
        }
        let reading = |rule, failure| Reading { rule, failure };
        let assemble =
            |prefix: Vec<Rule>, terminal: &mut dyn FnMut() -> Result<Option<Reading>, String>| {
                let mut prefix = prefix.into_iter();
                let mut terminal_read = false;
                diagnostic::snapshot(snap(vec![]), || {
                    if let Some(rule) = prefix.next() {
                        diagnostic::next(0, 1, || Ok(reading(rule, None)))
                    } else if terminal_read {
                        diagnostic::next(1, 0, || unreachable!())
                    } else {
                        terminal_read = true;
                        terminal()
                    }
                })
            };
        let verdict = |snapshot: Result<FirewallSnapshot, String>| {
            FirewallProbe::new(move || decide(true, &snapshot, Path::new(EXE), PORTS)).current()
        };
        let unknown = |snapshot| {
            let verdict = verdict(snapshot);
            assert!(
                matches!(&verdict, TailnetInbound::Unknown { error } if !error.is_empty()),
                "{verdict:?}"
            );
            assert_eq!(verdict.to_json()["state"], "unknown");
        };

        // Exhaustion succeeds both before any rules and after an accepted
        // allow/block rule. Failures must discard that partial snapshot.
        for prefix in [
            vec![],
            vec![rule("allow", true)],
            vec![rule("block", false)],
        ] {
            let complete = assemble(prefix.clone(), &mut || {
                diagnostic::next(1, 0, || -> Result<Reading, String> {
                    panic!("EOF has no rule")
                })
            });
            assert_eq!(complete, Ok(snap(prefix.clone())));
            assert_eq!(verdict(complete), run(snap(prefix.clone())));

            for (status, fetched) in [
                (0x8000_4005_u32 as i32, 0),
                (0x8000_4005_u32 as i32, 1),
                (0, 0),
                (0, 2),
                (1, 1),
                (2, 0),
            ] {
                unknown(assemble(prefix.clone(), &mut || {
                    diagnostic::next(status, fetched, || -> Result<Reading, String> {
                        panic!("invalid enumeration must not read a rule")
                    })
                }));
            }

            for (dispatch, present, cast_ok) in [
                (false, true, true),
                (true, false, true),
                (true, true, false),
                (true, true, true),
            ] {
                let result = assemble(prefix.clone(), &mut || {
                    diagnostic::next(0, 1, || {
                        diagnostic::interface(
                            dispatch,
                            || {
                                assert!(dispatch, "unexpected variant must not read the union");
                                present.then(|| reading(rule("candidate", true), None))
                            },
                            |r| {
                                if cast_ok {
                                    Ok(r)
                                } else {
                                    Err("firewall rule interface: HRESULT 0x80004002".into())
                                }
                            },
                        )
                    })
                });
                if dispatch && present && cast_ok {
                    let mut expected = prefix.clone();
                    expected.push(rule("candidate", true));
                    assert_eq!(result, Ok(snap(expected)));
                } else {
                    unknown(result);
                }
            }

            for property in [
                "Name",
                "Enabled",
                "Direction",
                "Action",
                "Profiles",
                "ApplicationName",
                "Protocol",
                "LocalPorts",
                "RemoteAddresses",
                "ServiceName",
                "LocalAppPackageId",
            ] {
                unknown(assemble(prefix.clone(), &mut || {
                    diagnostic::next(0, 1, || {
                        Ok(reading(
                            ports(rule("candidate", true), "9090,50051"),
                            Some(property),
                        ))
                    })
                }));
            }
        }

        // Successful empty strings retain their wildcard meaning. For
        // non-port protocols even a rejecting LocalPorts getter is irrelevant.
        for protocol in [PROTO_TCP, 17, PROTO_ANY, 1, 58] {
            let mut candidate = rule("", true);
            candidate.protocol = protocol;
            candidate.remote_addresses.clear();
            for failure in [None, Some("LocalPorts")] {
                let result = assemble(vec![], &mut || {
                    diagnostic::next(0, 1, || Ok(reading(candidate.clone(), failure)))
                });
                if failure.is_some() && (protocol == 6 || protocol == 17) {
                    unknown(result);
                } else {
                    let expected = snap(vec![candidate.clone()]);
                    assert_eq!(result, Ok(expected.clone()));
                    assert_eq!(verdict(result), run(expected));
                }
            }
        }

        // Any service (`*` too) or a package scopes the rule Windows returns.
        for (name, package) in [("svc:*", false), ("svc:Dnscache", false), ("Teams", true)] {
            let mut candidate = ports(rule(name, true), "9090,50051");
            candidate.scoped = package;
            let read = || Ok(reading(candidate.clone(), None));
            let result = assemble(vec![], &mut || diagnostic::next(0, 1, read));
            assert!(result.as_ref().is_ok_and(|s| s.rules[0].scoped), "{name}");
            assert!(verdict(result).is_blocked(), "{name}");
        }
    }

    #[test]
    fn no_tailnet_bind_is_not_applicable_even_if_the_snapshot_failed() {
        assert_eq!(
            decide(false, &Err("x".into()), Path::new(EXE), PORTS),
            TailnetInbound::NotApplicable
        );
    }

    /// A switch forgets the verdict while a read is in flight: that read's
    /// answer is not cached, so it cannot outlive the switch.
    #[test]
    fn forget_discards_an_overlapping_read() {
        let probe = Arc::new(std::sync::OnceLock::<Arc<FirewallProbe>>::new());
        let this = Arc::clone(&probe);
        let read = Arc::new(FirewallProbe::new(move || {
            this.get().unwrap().forget();
            allowed(None)
        }));
        probe.set(Arc::clone(&read)).ok().unwrap();
        assert_eq!(read.current(), allowed(None));
        assert_eq!(read.last(), None);
    }

    #[test]
    fn json_shape_and_probe_caching() {
        assert_eq!(
            allowed(None).to_json(),
            json!({"state": "allowed", "rule": null})
        );
        assert_eq!(
            allowed(Some("Tailscale-In")).to_json()["rule"],
            "Tailscale-In"
        );
        let j = blocked_by("deny-exe").to_json();
        assert_eq!(j["state"], "blocked");
        assert_eq!(j["reason"], "block_rule");
        assert_eq!(j["rule"], "deny-exe");
        assert_eq!(j["fix"], FIX_HINT);

        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let c = Arc::clone(&calls);
        let clock = Arc::new(Mutex::new(Instant::now()));
        let eval_clock = Arc::clone(&clock);
        let probe = FirewallProbe::new(move || {
            if c.fetch_add(1, std::sync::atomic::Ordering::SeqCst) == 1 {
                // A slow evaluation must get a full TTL after it completes.
                *eval_clock.lock().unwrap() += Duration::from_millis(2_000);
            }
            allowed(None)
        });
        let now = || *clock.lock().unwrap();
        let started = now();
        assert_eq!(probe.cached_with_clock(now), None);
        probe.current_with_clock(now);
        probe.current_with_clock(now);
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        *clock.lock().unwrap() = started + Duration::from_millis(4_999);
        assert_eq!(probe.cached_with_clock(now), Some(allowed(None)));
        assert_eq!(probe.current_with_clock(now), allowed(None));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
        for elapsed_ms in [5_000, 5_001] {
            *clock.lock().unwrap() = started + Duration::from_millis(elapsed_ms);
            assert_eq!(probe.cached_with_clock(now), None);
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);

        assert_eq!(probe.current_with_clock(now), allowed(None));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
        let completed = now();
        assert_eq!(probe.cached_with_clock(now), Some(allowed(None)));
        *clock.lock().unwrap() = completed + Duration::from_millis(4_999);
        assert_eq!(probe.cached_with_clock(now), Some(allowed(None)));
        assert_eq!(
            probe.current_with_clock(now).to_json(),
            json!({"state": "allowed", "rule": null})
        );
        for elapsed_ms in [5_000, 5_001] {
            *clock.lock().unwrap() = completed + Duration::from_millis(elapsed_ms);
            assert_eq!(probe.cached_with_clock(now), None);
        }
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 2);
    }

    #[cfg(not(target_os = "windows"))]
    #[test]
    fn system_probe_off_windows_is_not_applicable() {
        let binds = Arc::new(Mutex::new(vec!["100.100.1.2:9090".parse().unwrap()]));
        assert_eq!(
            FirewallProbe::system(binds, Default::default(), vec![]).current(),
            TailnetInbound::NotApplicable
        );
    }
}
