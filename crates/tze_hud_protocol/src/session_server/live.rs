use super::*;
use crate::live_ring::LiveRing;
use std::sync::OnceLock;
use tze_hud_scene::live::{LiveConfig, LiveEncoding, LiveError, LiveReader, LiveSurface};

struct Slots(OnceLock<LiveRing>);
impl LiveReader for Slots {
    fn fetch(&self, sequence: u64) -> Option<Vec<u8>> {
        self.0.get()?.read(sequence)
    }
}

pub(super) fn open(
    session: &StreamSession,
    live: &LiveSurface,
    request: OpenLiveSurface,
    wake: &tze_hud_scene::render_wake::RenderWakeNotifier,
) -> Result<LiveSurfaceStatus, LiveError> {
    if request.shared_memory && !session.local_peer {
        return Err(LiveError::Invalid);
    }
    let raw = match request.encoding.as_str() {
        "rgba8" => LiveEncoding::Rgba8,
        "nv12" => LiveEncoding::Nv12,
        "jpeg" if !request.shared_memory => LiveEncoding::Jpeg,
        "qoi" if !request.shared_memory => LiveEncoding::Qoi,
        _ => return Err(LiveError::Invalid),
    };
    let config = LiveConfig {
        width: request.width,
        height: request.height,
        fps: request.fps,
        encoding: raw,
    };
    let slots = request
        .shared_memory
        .then(|| Arc::new(Slots(OnceLock::new())));
    let stream_id = live.open(
        &session.session_id,
        session.authorization.clone(),
        config,
        slots.clone().map(|s| s as Arc<dyn LiveReader>),
        wake.clone(),
    )?;
    let mut mapping = String::new();
    if let Some(slots) = slots {
        // Reserve the complete budget and validate dimensions before creating the ring.
        let pixels = (request.width * request.height) as usize;
        let len = if request.encoding == "nv12" {
            pixels * 3 / 2
        } else {
            pixels * 4
        };
        let Ok((ring, name)) = LiveRing::create(len) else {
            live.close(&session.session_id, &stream_id);
            return Err(LiveError::Busy);
        };
        slots.0.get_or_init(|| ring);
        mapping = name;
    }
    Ok(LiveSurfaceStatus {
        stream_id,
        mapping,
        ..Default::default()
    })
}
