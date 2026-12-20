//! Drive the real HTTP client over in-memory streams. A paused runtime
//! advances to the earliest timer while the peer withholds the reply.
use super::*;
use tokio::io::{DuplexStream, duplex};

#[tokio::test(start_paused = true)]
async fn only_busy_input_retries_with_the_original_deadline() {
    let tool_error = |code, hint| {
        json!({"jsonrpc":"2.0", "id":1, "result":{
            "isError":true, "content":[{"type":"text", "text":json!({"code":code,"hint":hint}).to_string()}]
        }})
    };
    let busy = "input state busy; retry hud_input";
    for (tool, arguments, status, response, retries) in [
        (
            "hud_input",
            json!({"ack":["retained-id"]}),
            200,
            tool_error("INTERNAL", busy),
            true,
        ),
        (
            "hud_input",
            json!({"wait_ms":1000}),
            200,
            tool_error("INTERNAL", busy),
            true,
        ),
        (
            "hud_input",
            json!({}),
            200,
            tool_error("INTERNAL", "another runtime fault"),
            false,
        ),
        (
            "hud_input",
            json!({}),
            200,
            tool_error("NOT_ALLOWED", busy),
            false,
        ),
        (
            "hud_publish",
            json!({"surface":"zone:subtitle","content":"once"}),
            200,
            tool_error("INTERNAL", busy),
            false,
        ),
        (
            "hud_clear",
            json!({"surface":"zone:subtitle"}),
            200,
            tool_error("INTERNAL", busy),
            false,
        ),
        ("hud_input", json!({}), 401, json!({}), false),
        (
            "hud_input",
            json!({}),
            200,
            json!({"jsonrpc":"2.0","id":1,"error":{"code":-32600,"message":"invalid request"}}),
            false,
        ),
    ] {
        let (tx, mut incoming) = tokio::sync::mpsc::unbounded_channel::<DuplexStream>();
        let endpoint = Target {
            mcp: "fixture".into(),
            mcp_psk: "example".into(),
            pace: Duration::ZERO,
            human_wait: Duration::ZERO,
        };
        let start = Instant::now();
        let replies = tokio::spawn(async move {
            let mut requests = Vec::new();
            while let Some(mut stream) = incoming.recv().await {
                let attempt = requests.len();
                assert!(attempt < 2, "unexpected third request");
                let mut raw = Vec::new();
                let header_end = loop {
                    let mut byte = [0];
                    stream.read_exact(&mut byte).await.unwrap();
                    raw.push(byte[0]);
                    assert!(raw.len() < 8192, "bounded fixture request headers");
                    if raw.ends_with(b"\r\n\r\n") {
                        break raw.len();
                    }
                };
                let headers = std::str::from_utf8(&raw).unwrap();
                let length: usize = headers
                    .lines()
                    .find_map(|line| {
                        line.strip_prefix("Content-Length: ")
                            .map(|n| n.parse().unwrap())
                    })
                    .unwrap();
                assert!(length < 8192, "bounded fixture request body");
                raw.resize(header_end + length, 0);
                stream.read_exact(&mut raw[header_end..]).await.unwrap();
                let body: Value = serde_json::from_slice(&raw[header_end..]).unwrap();
                let poll = body["params"]["arguments"]["wait_ms"].as_u64().unwrap_or(0);
                requests.push(body);
                let payload = if attempt == 0 {
                    response.clone()
                } else {
                    let elapsed = start.elapsed().as_millis() as u64;
                    assert!((10..100).contains(&elapsed), "retry outside the recovery window");
                    if poll > 0 {
                        assert_eq!(poll + elapsed, 1000, "retry reset the input deadline");
                        // The peer stays pending past the recovery window.
                        // Only the original human-input deadline remains.
                        sleep_until(Instant::now() + Duration::from_millis(150)).await;
                    }
                    json!({"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"{\"items\":[],\"remaining\":0}"}]}})
                }.to_string();
                let status = if attempt == 0 { status } else { 200 };
                stream
                    .write_all(
                        format!(
                            "HTTP/1.0 {status} fixture\r\nContent-Length: {}\r\n\r\n{payload}",
                            payload.len()
                        )
                        .as_bytes(),
                    )
                    .await
                    .unwrap();
                stream.shutdown().await.unwrap();
            }
            requests
        });
        let mcp = Mcp(&endpoint);
        let call = mcp.call_over(tool, arguments.clone(), async || {
            let (client, server) = duplex(8192);
            tx.send(server).unwrap();
            Ok(client)
        });
        let result = tokio::time::timeout(Duration::from_secs(12), call)
            .await
            .expect("bounded fixture exchange");
        drop(tx);
        let requests = replies.await.unwrap();
        assert_eq!(requests[0]["params"]["arguments"], arguments);
        if retries {
            assert_eq!(
                result.expect("a typed scene-busy response is recoverable"),
                json!({"items":[],"remaining":0})
            );
            assert_eq!(requests.len(), 2, "one failed attempt and one success");
            if arguments.get("wait_ms").is_some() {
                let remaining = requests[1]["params"]["arguments"]["wait_ms"]
                    .as_u64()
                    .unwrap();
                assert!(
                    remaining > 0 && remaining < 1000,
                    "retry retains the original input deadline"
                );
            } else {
                assert_eq!(
                    requests[1]["params"]["arguments"], arguments,
                    "repeat the same ACK, without an extra event"
                );
            }
        } else {
            assert!(result.is_err(), "terminal errors and other tools must fail");
            assert_eq!(requests.len(), 1, "no retry for this error/tool");
        }
    }
}
