//! Pipe the paired PSK on stdin, then pass endpoint, agent, grpc|shm and
//! 1..15 (or 60 for a producer-overdrive run). No pixels travel through MCP.
use std::time::Duration;
use tokio::{
    sync::mpsc,
    time::{Instant, MissedTickBehavior, interval, timeout},
};
use tze_hud_protocol::{
    auth::psk_credential,
    live_ring::LiveRing,
    proto::{
        self,
        session::{
            client_message::Payload as Send, hud_session_client::HudSessionClient,
            server_message::Payload as Receive, *,
        },
    },
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
const PIP: &str = "zone:pip";

struct Sender {
    tx: mpsc::Sender<ClientMessage>,
    seq: u64,
}
impl Sender {
    async fn send(&mut self, payload: Send) -> Result<u64> {
        self.seq += 1;
        self.tx
            .send(ClientMessage {
                sequence: self.seq,
                payload: Some(payload),
                ..Default::default()
            })
            .await
            .map_err(|_| "session closed")?;
        Ok(self.seq)
    }
}

async fn response(stream: &mut tonic::Streaming<ServerMessage>, seq: u64) -> Result<RequestResult> {
    loop {
        let message = timeout(Duration::from_secs(5), stream.message())
            .await??
            .ok_or("disconnected")?;
        if let Some(Receive::RequestResult(r)) = message.payload
            && r.seq == seq
        {
            return Ok(r);
        }
    }
}

async fn reply(stream: &mut tonic::Streaming<ServerMessage>, seq: u64) -> Result<RequestResult> {
    let r = response(stream, seq).await?;
    if r.ok { Ok(r) } else { Err(r.code.into()) }
}

fn image(frame: u64) -> Vec<u8> {
    let mut pixels = vec![0; 1280 * 720 * 4];
    for (i, p) in pixels.chunks_exact_mut(4).enumerate() {
        let (x, y) = (i % 1280, i / 1280);
        let grid = x % 80 < 2 || y % 80 < 2;
        let shade = if grid {
            255
        } else {
            ((x + y) / (1 + 64 / (frame as usize + 1))) as u8
        };
        p.copy_from_slice(&[shade, if grid { 255 } else { frame as u8 }, 160, 255]);
    }
    pixels
}

async fn run(args: Vec<String>, key: &str, duration: Duration) -> Result<()> {
    let [endpoint, agent, transport, rate] = args.as_slice() else {
        return Err("need endpoint agent grpc|shm fps".into());
    };
    let offered = rate.parse::<u32>()?;
    if !matches!(offered, 1..=15 | 60) || !matches!(transport.as_str(), "grpc" | "shm") {
        return Err("invalid rate or transport".into());
    }
    let shared_memory = transport == "shm";
    let fps = offered.min(15);
    let mut client = HudSessionClient::connect(endpoint.clone()).await?;
    let (tx, rx) = mpsc::channel(1);
    let mut sender = Sender { tx, seq: 0 };
    sender
        .send(Send::SessionInit(SessionInit {
            agent_id: agent.clone(),
            auth_credential: Some(psk_credential(key.trim())),
        }))
        .await?;
    let mut stream = client
        .session(tokio_stream::wrappers::ReceiverStream::new(rx))
        .await?
        .into_inner();
    if !matches!(stream.message().await?.and_then(|m|m.payload),Some(Receive::SessionEstablished(s)) if s.live_surface)
    {
        return Err("live producer unavailable".into());
    }
    let trials = if offered == 60 { 30 } else { 1 };
    let mut heartbeat = Vec::new();
    let mut clears = Vec::new();
    for trial in 0..trials {
        let open = OpenLiveSurface {
            width: 1280,
            height: 720,
            fps,
            encoding: "rgba8".into(),
            shared_memory,
        };
        // Clear acknowledges removal before the previous GPU slot retires.
        let until = Instant::now() + Duration::from_secs(3);
        let status = loop {
            let seq = sender.send(Send::OpenLiveSurface(open.clone())).await?;
            let result = response(&mut stream, seq).await?;
            if result.ok {
                break result.live.ok_or("missing live status")?;
            }
            if trial == 0 || result.code != "BUDGET_EXCEEDED" || Instant::now() >= until {
                return Err(result.code.into());
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        };
        let id = status.stream_id;
        let ring = shared_memory
            .then(|| LiveRing::connect(&status.mapping, 1280 * 720 * 4))
            .transpose()?;
        let frame = |n| {
            let mut pixels = image(n);
            if let Some(ring) = &ring {
                if !ring.write(n, &pixels) {
                    return None;
                }
                pixels = Vec::new();
            }
            Some(Send::PushLiveFrame(PushLiveFrame {
                stream_id: id.clone(),
                frame_sequence: n,
                pixels,
            }))
        };
        sender.send(frame(1).ok_or("first slot busy")?).await?;
        let limit = Instant::now() + Duration::from_secs(3);
        loop {
            let result = reply(
                &mut stream,
                sender.send(Send::QueryLiveSurface(id.clone())).await?,
            )
            .await?;
            if result.live.is_some_and(|s| s.ready) {
                break;
            }
            if Instant::now() >= limit {
                return Err("image not ready".into());
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let publish = Publish {
            surface: PIP.into(),
            content: Some(proto::ZoneContent {
                payload: Some(proto::zone_content::Payload::LiveSurface(id.clone())),
            }),
            ..Default::default()
        };
        reply(&mut stream, sender.send(Send::Publish(publish)).await?).await?;
        let start = Instant::now();
        let mut tick = interval(Duration::from_secs_f64(1. / offered as f64));
        tick.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut beat = interval(Duration::from_secs(1));
        let mut hold = interval(Duration::from_secs(20));
        hold.tick().await;
        let end = start + duration / trials;
        let mut n = 1;
        let mut next = start;
        let mut sent_frames = 1u64;
        loop {
            tokio::select! {
                biased;
                _=tokio::time::sleep_until(end)=>break,
                _=beat.tick()=>{
                    let sent=Instant::now();
                    sender.send(Send::Heartbeat(Heartbeat{timestamp_mono_us:start.elapsed().as_micros() as u64})).await?;
                    while !matches!(timeout(Duration::from_secs(5),stream.message()).await??.ok_or("disconnected")?.payload,Some(Receive::Heartbeat(_))) {}
                    heartbeat.push(sent.elapsed());
                },
                _=hold.tick()=>{
                    reply(&mut stream,sender.send(Send::Hold(Hold{surface:PIP.into(),ttl_ms:30_000})).await?).await?;
                },
                _=tick.tick()=>{
                    n+=1;
                    let now=Instant::now();
                    if now<next || sender.tx.capacity()==0 {continue;}
                    if let Some(msg)=frame(n) {
                        sender.send(msg).await?;
                        sent_frames+=1;
                        if offered>fps {next=now+Duration::from_millis(59);}
                    }
                }
            }
        }
        let sent = Instant::now();
        reply(
            &mut stream,
            sender
                .send(Send::Clear(Clear {
                    surface: PIP.into(),
                    ..Default::default()
                }))
                .await?,
        )
        .await?;
        clears.push(sent.elapsed());
        println!(
            "trial={} offered={n} sent={sent_frames} pixel_bytes={}",
            trial + 1,
            sent_frames * 1280 * 720 * 4
        );
    }
    for (label, mut samples) in [("heartbeat", heartbeat), ("clear", clears)] {
        samples.sort_unstable();
        println!(
            "{label} n={} p95={:?}",
            samples.len(),
            samples[(samples.len() * 95).div_ceil(100) - 1]
        );
    }
    Ok(())
}
#[tokio::main]
async fn main() -> Result<()> {
    let mut key = String::new();
    std::io::stdin().read_line(&mut key)?;
    run(
        std::env::args().skip(1).collect(),
        &key,
        Duration::from_secs(60),
    )
    .await
}

#[tokio::test]
async fn producer_sends_full_size_frames_over_both_transports() {
    use tze_hud_protocol::session_server::HudSessionImpl;
    use tze_hud_scene::{SceneGraph, ZoneRegistry};
    let mut scene = SceneGraph::new(1280., 720.);
    scene.create_tab("Main", 0).unwrap();
    scene.zone_registry = ZoneRegistry::with_defaults();
    let service = HudSessionImpl::new(scene, "fixture");
    let listener = tokio::net::TcpListener::bind("[::1]:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(hud_session_server::HudSessionServer::new(service))
            .serve_with_incoming(tonic::transport::server::TcpIncoming::from(listener))
            .await
            .unwrap();
    });
    for transport in ["grpc", "shm"] {
        run(
            vec![
                endpoint.clone(),
                transport.into(),
                transport.into(),
                "15".into(),
            ],
            "fixture",
            Duration::from_millis(200),
        )
        .await
        .unwrap();
    }
    server.abort();
}
