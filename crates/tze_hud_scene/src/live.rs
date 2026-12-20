//! A single latest-image mailbox. Only binding and retirement mutate the scene.
//! Lock order is pairing → mailbox. Decode, copying SHM and wake callbacks run unlocked.
use crate::{
    clock::{Clock, SystemClock},
    config::agents::PairingAuthorization,
    render_wake::RenderWakeNotifier,
};
use std::{
    sync::{Arc, Condvar, Mutex, MutexGuard},
    time::Duration,
};

const SECOND: u64 = 1_000_000;
const MAX_PAUSE: u64 = crate::graph::SceneGraph::DEFAULT_MAX_SUSPENSION_MS * 1000;
const SILENCE: u64 = 3 * SECOND;
const MAX_FRAME: usize = 4 << 20;
const RATE: u64 = 60 << 20;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveEncoding {
    Rgba8,
    Nv12,
    Jpeg,
    Qoi,
}
#[derive(Debug, Clone, Copy)]
pub struct LiveConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub encoding: LiveEncoding,
}
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LiveError {
    Invalid,
    Busy,
}
pub struct LiveFrame {
    pub width: u32,
    pub height: u32,
    pub sequence: u64,
    pub nv12: bool,
    pub pixels: Vec<u8>,
}
impl std::fmt::Debug for LiveFrame {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveFrame")
            .field("sequence", &self.sequence)
            .finish_non_exhaustive()
    }
}
pub trait LiveReader: Send + Sync {
    fn fetch(&self, sequence: u64) -> Option<Vec<u8>>;
}
pub type Charge = Arc<dyn Send + Sync>;
pub type Budget = Arc<dyn Fn(&str) -> Option<Charge> + Send + Sync>;
struct Candidate {
    sequence: u64,
    received: u64,
    bytes: Vec<u8>,
}
struct Stream {
    id: String,
    owner: String,
    auth: PairingAuthorization,
    config: LiveConfig,
    wake: RenderWakeNotifier,
    reader: Option<Arc<dyn LiveReader>>,
    charge: Charge,
    bound: bool,
    expires: u64,
    next: u64,
    highest: u64,
    submitted: u64,
    tokens: u64,
    refill: u64,
    pending: Option<Candidate>,
    frame: Option<Arc<LiveFrame>>,
    fresh_until: u64,
}
struct State {
    clock: Arc<dyn Clock>,
    budget: Option<Budget>,
    stream: Option<Stream>,
    pause: Option<u64>,
    epoch: u64,
    hidden: bool,
    simplified: bool,
    pixel_wake: Option<RenderWakeNotifier>,
}
impl State {
    fn pause_left(&self) -> Option<u64> {
        self.pause
            .map(|start| MAX_PAUSE.saturating_sub(self.clock.monotonic_us().saturating_sub(start)))
    }
    fn now(&self) -> u64 {
        self.pause.unwrap_or_else(|| self.clock.monotonic_us())
    }
}
#[derive(Clone)]
pub struct LiveSurface(Arc<(Mutex<State>, Condvar)>);
impl std::fmt::Debug for LiveSurface {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("LiveSurface")
    }
}
impl Default for LiveSurface {
    fn default() -> Self {
        Self::new(Arc::new(SystemClock::new()))
    }
}
impl LiveConfig {
    fn valid(self, local: bool) -> bool {
        (1..=1280).contains(&self.width)
            && (1..=720).contains(&self.height)
            && (1..=15).contains(&self.fps)
            && (!local || matches!(self.encoding, LiveEncoding::Rgba8 | LiveEncoding::Nv12))
            && (self.encoding != LiveEncoding::Nv12 || (self.width | self.height) & 1 == 0)
    }
    fn packed_size(self) -> Option<usize> {
        let area = (self.width * self.height) as usize;
        match self.encoding {
            LiveEncoding::Rgba8 => Some(area * 4),
            LiveEncoding::Nv12 => Some(area * 3 / 2),
            _ => None,
        }
    }
    fn decode(self, c: Candidate) -> Option<LiveFrame> {
        use zune_core::{bytestream::ZCursor, colorspace::ColorSpace, options::DecoderOptions};
        let pixels = match self.encoding {
            LiveEncoding::Rgba8 | LiveEncoding::Nv12 => c.bytes,
            LiveEncoding::Qoi => {
                let mut decoder = qoi::Decoder::new(&c.bytes)
                    .ok()?
                    .with_channels(qoi::Channels::Rgba);
                let header = decoder.header();
                if (header.width, header.height) != (self.width, self.height) {
                    return None;
                }
                decoder.decode_to_vec().ok()?
            }
            LiveEncoding::Jpeg => {
                let opts = DecoderOptions::default()
                    .set_max_width(self.width as usize)
                    .set_max_height(self.height as usize)
                    .set_strict_mode(true)
                    .jpeg_set_max_scans(32)
                    .jpeg_set_out_colorspace(ColorSpace::RGBA);
                let mut decoder =
                    zune_jpeg::JpegDecoder::new_with_options(ZCursor::new(&c.bytes), opts);
                decoder.decode_headers().ok()?;
                let info = decoder.info()?;
                if (u32::from(info.width), u32::from(info.height)) != (self.width, self.height) {
                    return None;
                }
                let pixels = decoder.decode().ok()?;
                if pixels.len() != (self.width * self.height * 4) as usize {
                    return None;
                }
                pixels
            }
        };
        Some(LiveFrame {
            width: self.width,
            height: self.height,
            sequence: c.sequence,
            nv12: self.encoding == LiveEncoding::Nv12,
            pixels,
        })
    }
}
impl LiveSurface {
    pub fn new(clock: Arc<dyn Clock>) -> Self {
        Self(Arc::new((
            Mutex::new(State {
                clock,
                budget: None,
                stream: None,
                pause: None,
                epoch: 0,
                hidden: false,
                simplified: false,
                pixel_wake: None,
            }),
            Condvar::new(),
        )))
    }
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0.0.lock().unwrap_or_else(|e| e.into_inner())
    }
    pub fn set_clock(&self, clock: Arc<dyn Clock>) {
        self.lock().clock = clock;
        self.0.1.notify_all();
    }
    pub fn set_budget(&self, budget: Budget) {
        self.lock().budget = Some(budget);
    }
    pub fn set_pixel_wake(&self, wake: RenderWakeNotifier) {
        self.lock().pixel_wake = Some(wake);
    }
    pub fn set_view(&self, hidden: bool, simplified: bool) {
        let mut s = self.lock();
        if hidden != s.hidden || simplified != s.simplified {
            s.hidden = hidden;
            s.simplified = simplified;
            self.0.1.notify_all();
        }
    }
    pub fn set_paused(&self, paused: bool) {
        let mut s = self.lock();
        if paused == s.pause.is_some() {
            return;
        }
        let now = s.clock.monotonic_us();
        s.epoch = s.epoch.wrapping_add(1);
        let shift = now.saturating_sub(s.now());
        if s.pause_left() == Some(0) {
            s.stream = None;
        }
        s.pause = paused.then_some(now);
        if let Some(st) = &mut s.stream {
            st.pending = None;
            st.expires = st.expires.saturating_add(shift);
            st.fresh_until = st.fresh_until.saturating_add(shift);
        }
        self.0.1.notify_all();
    }
    pub fn open(
        &self,
        owner: &str,
        auth: PairingAuthorization,
        config: LiveConfig,
        reader: Option<Arc<dyn LiveReader>>,
        wake: RenderWakeNotifier,
    ) -> Result<String, LiveError> {
        if !config.valid(reader.is_some()) {
            return Err(LiveError::Invalid);
        }
        auth.clone()
            .with_live_grants(|_| {
                let mut s = self.lock();
                if s.pause.is_some() {
                    return Err(LiveError::Invalid);
                }
                if s.stream.is_some() {
                    return Err(LiveError::Busy);
                }
                let id = uuid::Uuid::now_v7().simple().to_string();
                let charge = match &s.budget {
                    Some(reserve) => reserve(&id).ok_or(LiveError::Busy)?,
                    None if cfg!(any(test, feature = "test-support")) => Arc::new(()) as Charge,
                    None => return Err(LiveError::Busy),
                };
                let now = s.now();
                let worker = self.clone();
                let generation = id.clone();
                s.stream = Some(Stream {
                    id: id.clone(),
                    owner: owner.into(),
                    auth,
                    config,
                    reader,
                    charge,
                    wake,
                    bound: false,
                    expires: now.saturating_add(10 * SECOND),
                    next: now,
                    highest: 0,
                    submitted: 0,
                    tokens: MAX_FRAME as u64,
                    refill: now,
                    pending: None,
                    frame: None,
                    fresh_until: 0,
                });
                if std::thread::Builder::new()
                    .name("live-preview".into())
                    .spawn(move || worker.run(&generation))
                    .is_err()
                {
                    s.stream = None;
                    return Err(LiveError::Busy);
                }
                Ok(id)
            })
            .unwrap_or(Err(LiveError::Invalid))
    }
    pub fn query(&self, owner: &str, id: &str) -> Option<(bool, u64)> {
        let auth = self.lock().stream.as_ref()?.auth.clone();
        auth.with_live_grants(|_| {
            let s = self.lock();
            let st = s.stream.as_ref()?;
            let now = s.now();
            if st.auth != auth
                || st.owner != owner
                || st.id != id
                || now >= st.expires
                || s.pause_left() == Some(0)
            {
                return None;
            }
            Some((
                st.bound || (st.frame.is_some() && now < st.fresh_until),
                st.highest,
            ))
        })?
    }
    pub fn push(&self, owner: &str, id: &str, sequence: u64, bytes: Vec<u8>) {
        // Debit before the first shared-memory copy, including stale slot
        // notifications. Retain the reservation through a concurrent close.
        let (auth, reader, epoch, received, cost, _charge) = {
            let mut state = self.lock();
            if state.pause.is_some() {
                return;
            }
            let now = state.now();
            let epoch = state.epoch;
            let Some(st) = &mut state.stream else { return };
            if st.owner != owner || st.id != id || sequence <= st.highest || now >= st.expires {
                return;
            }
            let cost = st.config.packed_size().unwrap_or(bytes.len());
            if !(1..MAX_FRAME).contains(&cost)
                || bytes.len() != if st.reader.is_some() { 0 } else { cost }
            {
                return;
            }
            let refill = now.saturating_sub(st.refill).min(SECOND) * RATE / SECOND;
            st.tokens = (st.tokens + refill).min(MAX_FRAME as u64);
            st.refill = now;
            let Some(left) = st.tokens.checked_sub(cost as u64) else {
                return;
            };
            st.tokens = left;
            (
                st.auth.clone(),
                st.reader.clone(),
                epoch,
                now,
                cost,
                st.charge.clone(),
            )
        };
        let bytes = if let Some(reader) = reader {
            let Some(data) = reader.fetch(sequence) else {
                return;
            };
            if data.len() != cost {
                return;
            }
            data
        } else {
            bytes
        };
        auth.with_live_grants(|_| {
            let mut s = self.lock();
            if s.epoch != epoch || s.pause.is_some() {
                return;
            }
            let now = s.now();
            let Some(st) = &mut s.stream else { return };
            if st.id != id || sequence <= st.highest || now >= st.expires {
                return;
            }
            st.highest = sequence;
            if st.bound {
                st.expires = received.saturating_add(SILENCE);
            }
            st.pending = Some(Candidate {
                sequence,
                received,
                bytes,
            });
            self.0.1.notify_one();
        });
    }
    /// Discovery is scoped to an unbound stream of the caller's own pairing.
    /// Compare the resolved identity only. Bind rechecks readiness and authority.
    pub fn can_publish(&self, auth: &PairingAuthorization) -> bool {
        let s = self.lock();
        s.stream
            .as_ref()
            .is_some_and(|st| !st.bound && &st.auth == auth && s.now() < st.expires)
    }
    pub fn bind(&self, id: &str, auth: &PairingAuthorization) -> bool {
        let mut s = self.lock();
        let now = s.now();
        if s.pause.is_some() {
            return false;
        }
        let Some(st) = &mut s.stream else {
            return false;
        };
        if st.id != id
            || &st.auth != auth
            || st.bound
            || now >= st.expires
            || st.frame.is_none()
            || now >= st.fresh_until
        {
            return false;
        }
        st.bound = true;
        st.expires = now.saturating_add(SILENCE);
        self.0.1.notify_one();
        true
    }
    pub fn frame(&self, id: &str) -> Option<Arc<LiveFrame>> {
        self.charged_frame(id).map(|(f, _)| f)
    }
    pub fn charged_frame(&self, id: &str) -> Option<(Arc<LiveFrame>, Charge)> {
        let s = self.lock();
        let st = s.stream.as_ref()?;
        if st.id != id || !st.bound || s.hidden || s.now() >= st.fresh_until {
            return None;
        }
        Some((st.frame.clone()?, st.charge.clone()))
    }
    /// First queue submission only. A racing replacement cannot be credited
    /// to the old frame. This is intentionally not exposed on either API.
    pub fn record_submit(&self, id: &str, sequence: u64) -> Option<u64> {
        let mut s = self.lock();
        let now = s.now();
        let st = s.stream.as_mut()?;
        if st.id != id || st.submitted >= sequence || st.frame.as_ref()?.sequence != sequence {
            return None;
        }
        st.submitted = sequence;
        Some(now.saturating_sub(st.fresh_until.saturating_sub(SILENCE)))
    }
    pub fn set_hidden(&self, hidden: bool) {
        let mut s = self.lock();
        if s.hidden != hidden {
            s.hidden = hidden;
            self.0.1.notify_all();
        }
    }
    pub fn drain_revoked(&self) {
        let snapshot = self
            .lock()
            .stream
            .as_ref()
            .map(|st| (st.id.clone(), st.auth.clone()));
        if let Some((id, auth)) = snapshot
            && auth.with_live_grants(|_| ()).is_none()
        {
            self.retire(&id);
        }
    }
    pub fn reconcile(&self, active: Option<&str>) -> bool {
        let mut s = self.lock();
        let Some(st) = &s.stream else {
            return active.is_some();
        };
        let matches = active == Some(&st.id) && st.bound;
        let expired = s.now() >= st.expires || s.pause_left() == Some(0);
        if expired || (st.bound && !matches) {
            s.stream = None;
            self.0.1.notify_all();
        }
        active.is_some() && (!matches || expired)
    }
    fn remove(&self, check: impl FnOnce(&Stream) -> bool) -> bool {
        let mut s = self.lock();
        if !s.stream.as_ref().is_some_and(check) {
            return false;
        }
        let st = s.stream.take().unwrap();
        drop(s);
        self.0.1.notify_all();
        if st.bound {
            st.wake.notify();
        }
        true
    }
    pub fn close(&self, owner: &str, id: &str) -> bool {
        self.remove(|s| s.owner == owner && s.id == id)
    }
    pub fn disconnect(&self, owner: &str) {
        self.remove(|s| s.owner == owner);
    }
    pub fn retire(&self, id: &str) {
        self.remove(|s| s.id == id);
    }
    fn run(&self, id: &str) {
        let mut s = self.lock();
        loop {
            let now = s.now();
            let (hidden, simplified, epoch, pause_left) =
                (s.hidden, s.simplified, s.epoch, s.pause_left());
            let Some(st) = s.stream.as_mut().filter(|v| v.id == id) else {
                return;
            };
            if let Some(left) = pause_left
                && left > 0
            {
                s = self
                    .0
                    .1
                    .wait_timeout(s, Duration::from_micros(left))
                    .unwrap_or_else(|e| e.into_inner())
                    .0;
                continue;
            }
            if now >= st.expires || pause_left.is_some() {
                drop(s);
                self.retire(id);
                return;
            }
            let can_decode = st.pending.is_some() && (!hidden || (!st.bound && st.frame.is_none()));
            if can_decode && now >= st.next {
                let c = st.pending.take().unwrap();
                let fresh_until = c.received.saturating_add(SILENCE);
                let config = st.config;
                let auth = st.auth.clone();
                let charge = st.charge.clone();
                st.next = now
                    + SECOND.div_ceil(u64::from(if simplified {
                        config.fps.min(5)
                    } else {
                        config.fps
                    }));
                drop(s);
                let frame = std::panic::catch_unwind(|| config.decode(c)).ok().flatten();
                let wake = auth.with_live_grants(|_| {
                    let mut s = self.lock();
                    let now = s.now();
                    if s.epoch != epoch || s.pause.is_some() || now >= fresh_until {
                        return None;
                    }
                    let hidden = s.hidden;
                    let st = s
                        .stream
                        .as_mut()
                        .filter(|v| v.id == id && now < v.expires)?;
                    let frame = frame?;
                    st.frame = Some(Arc::new(frame));
                    st.fresh_until = fresh_until;
                    if !st.bound || hidden {
                        return None;
                    }
                    let fallback = st.wake.clone();
                    Some(s.pixel_wake.clone().unwrap_or(fallback))
                });
                drop(charge);
                match wake {
                    None => {
                        self.retire(id);
                        return;
                    }
                    Some(Some(w)) => w.notify(),
                    Some(None) => {}
                }
                s = self.lock();
                continue;
            }
            if st.frame.is_some() && now >= st.fresh_until {
                st.frame = None;
                if !st.bound && st.pending.is_some() {
                    continue;
                }
                if st.bound && !hidden {
                    let wake = s
                        .pixel_wake
                        .clone()
                        .unwrap_or_else(|| s.stream.as_ref().unwrap().wake.clone());
                    drop(s);
                    wake.notify();
                    s = self.lock();
                    continue;
                }
            }
            let mut deadline = st.expires;
            if st.frame.is_some() {
                deadline = deadline.min(st.fresh_until);
            }
            if can_decode {
                deadline = deadline.min(st.next);
            }
            s = self
                .0
                .1
                .wait_timeout(s, Duration::from_micros(deadline - now))
                .unwrap_or_else(|e| e.into_inner())
                .0;
        }
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn seed_ready(&self, auth: PairingAuthorization) -> String {
        let id = self
            .open(
                "test",
                auth,
                LiveConfig {
                    width: 1,
                    height: 1,
                    fps: 15,
                    encoding: LiveEncoding::Rgba8,
                },
                None,
                Default::default(),
            )
            .unwrap();
        let mut s = self.lock();
        let now = s.now();
        let st = s.stream.as_mut().unwrap();
        st.frame = Some(Arc::new(LiveFrame {
            width: 1,
            height: 1,
            sequence: 1,
            nv12: false,
            pixels: vec![255; 4],
        }));
        st.fresh_until = now.saturating_add(SILENCE);
        id
    }
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_test_frame(&self, id: &str, frame: LiveFrame) {
        if self.lock().stream.is_none() {
            self.seed_ready(Default::default());
        }
        let mut s = self.lock();
        let st = s.stream.as_mut().unwrap();
        st.id = id.to_owned();
        st.bound = true;
        st.frame = Some(Arc::new(frame));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::clock::TestClock;

    #[test]
    fn live_hidden_coalesces_and_pause_freezes_silence_without_replaying_input() {
        let clock = Arc::new(TestClock::new(10));
        let live = LiveSurface::new(clock.clone());
        let auth = PairingAuthorization::default();
        let id = live.seed_ready(auth.clone());
        assert!(!live.bind(&id, &PairingAuthorization::default()));
        assert!(live.bind(&id, &auth));
        assert!(!live.bind(&id, &auth));
        let (tx, rx) = std::sync::mpsc::channel();
        live.set_pixel_wake(RenderWakeNotifier::new(move || {
            let _ = tx.send(());
        }));
        live.set_hidden(true);
        for i in 1..=10 {
            clock.advance(1000);
            live.push("test", &id, i, vec![i as u8; 4]);
        }
        live.push("test", &id, 12, vec![12; 4]);
        live.push("test", &id, 11, vec![11; 4]);
        live.push("test", &id, 13, vec![13; 3]);
        live.push("other", &id, 14, vec![14; 4]);
        assert_eq!(live.query("test", &id), Some((true, 12)));
        assert!(live.frame(&id).is_none());
        assert!(rx.try_recv().is_err());
        live.set_hidden(false);
        rx.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(live.frame(&id).unwrap().pixels, [12; 4]);
        clock.advance(4);
        assert_eq!(live.record_submit(&id, 12), Some(4000));
        assert_eq!(live.record_submit(&id, 12), None);
        live.set_paused(true);
        clock.advance(12_000);
        live.push("test", &id, 15, vec![1; 4]);
        live.set_paused(false);
        assert_eq!(live.frame(&id).unwrap().sequence, 12);
        assert_eq!(live.query("test", &id), Some((true, 12)));
        clock.advance(2995);
        assert!(!live.reconcile(Some(&id)));
        clock.advance(1);
        assert!(live.reconcile(Some(&id)));
        assert!(live.frame(&id).is_none());
    }

    #[test]
    fn live_open_expires_without_binding_and_qoi_checks_dimensions_before_allocating() {
        let clock = Arc::new(TestClock::new(0));
        let live = LiveSurface::new(clock.clone());
        let mut config = LiveConfig {
            width: 2,
            height: 1,
            fps: 1,
            encoding: LiveEncoding::Qoi,
        };
        let open = |config| live.open("a", Default::default(), config, None, Default::default());
        let id = open(config).unwrap();
        assert_eq!(open(config), Err(LiveError::Busy));
        clock.advance(9999);
        live.push("a", &id, 1, qoi::encode_to_vec([1u8; 6], 2, 1).unwrap());
        clock.advance(1);
        live.reconcile(None);
        assert_eq!(live.query("a", &id), None);
        let candidate = || Candidate {
            sequence: 1,
            received: 0,
            bytes: qoi::encode_to_vec([1u8; 6], 2, 1).unwrap(),
        };
        assert_eq!(
            config.decode(candidate()).unwrap().pixels,
            [1, 1, 1, 255, 1, 1, 1, 255]
        );
        config.width = 1;
        assert!(config.decode(candidate()).is_none());
        config.encoding = LiveEncoding::Nv12;
        assert_eq!(open(config), Err(LiveError::Invalid));
        config.width = 1281;
        config.encoding = LiveEncoding::Rgba8;
        assert_eq!(open(config), Err(LiveError::Invalid));
    }
}
