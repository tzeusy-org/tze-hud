use super::*;
use crate::proto::{self, zone_content};

fn open(shm: bool) -> ClientPayload {
    ClientPayload::OpenLiveSurface(OpenLiveSurface {
        width: 4,
        height: 2,
        fps: 15,
        encoding: "rgba8".into(),
        shared_memory: shm,
    })
}

#[tokio::test]
async fn live_open_requires_upload_and_publish_permissions() {
    let (tx, mut stream, _, server, _) = verb_agent("zone-only-agent").await;
    assert_eq!(
        request(&tx, &mut stream, 2, open(false)).await.code,
        "NOT_ALLOWED"
    );
    server.abort();
}

#[tokio::test]
async fn live_transports_replay_transactions_but_never_ack_frames() {
    let (tx, mut stream, state, server, _) = verb_agent("live-agent").await;
    let mut seq = 2;
    for shm in [false, true] {
        let response = request(&tx, &mut stream, seq, open(shm)).await;
        assert!(response.ok, "{}", response.hint);
        let status = response.live.unwrap();
        assert!(!status.ready);
        let id = status.stream_id;
        let publish = Publish {
            surface: "zone:pip".into(),
            content: Some(proto::ZoneContent {
                payload: Some(zone_content::Payload::LiveSurface(id.clone())),
            }),
            ..Default::default()
        };
        seq += 1;
        assert_eq!(
            request(
                &tx,
                &mut stream,
                seq,
                ClientPayload::Publish(publish.clone())
            )
            .await
            .code,
            "INVALID_ARGUMENT"
        );
        let pixels = vec![140; 32];
        let writer = shm.then(|| crate::live_ring::LiveRing::connect(&status.mapping, 32).unwrap());
        if let Some(ring) = &writer {
            assert!(ring.write(10, &pixels));
        }
        seq += 1;
        tx.send(ClientMessage {
            sequence: seq,
            payload: Some(ClientPayload::PushLiveFrame(PushLiveFrame {
                stream_id: id.clone(),
                frame_sequence: 10,
                pixels: if shm { Vec::new() } else { pixels },
            })),
            ..Default::default()
        })
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                seq += 1;
                let r = request(
                    &tx,
                    &mut stream,
                    seq,
                    ClientPayload::QueryLiveSurface(id.clone()),
                )
                .await;
                assert_eq!(r.seq, seq);
                let s = r.live.unwrap();
                assert_eq!(s.admitted_sequence, 10);
                if s.ready {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        })
        .await
        .unwrap();
        for (ttl_ms, present_at_us, expires_at_us) in [(60001, 0, 0), (0, 1, 0), (0, 0, 1)] {
            seq += 1;
            let p = Publish {
                ttl_ms,
                present_at_us,
                expires_at_us,
                ..publish.clone()
            };
            assert_eq!(
                request(&tx, &mut stream, seq, ClientPayload::Publish(p))
                    .await
                    .code,
                "INVALID_ARGUMENT"
            );
        }
        seq += 1;
        for _ in 0..2 {
            let result = request(
                &tx,
                &mut stream,
                seq,
                ClientPayload::Publish(publish.clone()),
            )
            .await;
            assert!(result.ok, "{}", result.hint);
        }
        seq += 1;
        assert!(
            !request(&tx, &mut stream, seq, ClientPayload::Publish(publish))
                .await
                .ok
        );
        seq += 1;
        assert_eq!(
            request(
                &tx,
                &mut stream,
                seq,
                ClientPayload::Hold(Hold {
                    surface: "zone:pip".into(),
                    ttl_ms: 0
                })
            )
            .await
            .code,
            "INVALID_ARGUMENT"
        );
        seq += 1;
        assert!(
            request(&tx, &mut stream, seq, ClientPayload::CloseLiveSurface(id))
                .await
                .ok
        );
        assert!(
            state
                .lock()
                .await
                .scene
                .lock()
                .await
                .zone_registry
                .active_for_zone("pip")
                .is_empty()
        );
        seq += 1;
    }
    server.abort();
}
