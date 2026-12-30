//! Exercise the real transports on loopback. Keep the synthetic servers independent of user auth.
use freehand_core::auth::{CredentialSource, ResolvedCredential};
use freehand_core::config::SessionConfig;
use freehand_core::providers::{call_provider_with_retries, ProviderError, ProviderTurnOutput};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout, Instant};
use tokio_tungstenite::tungstenite::Message;
use tokio_util::sync::CancellationToken;

const OK: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n";
const END: &str = r#"{"type":"response.completed","response":{"output":[]}}"#;
const TICK: Duration = Duration::from_millis(45);

async fn call(
    listener: &TcpListener,
    scheme: &str,
    idle_ms: u64,
    cancel: CancellationToken,
    on_retry: impl Fn(u32, Option<u16>, f64, &str),
) -> Result<ProviderTurnOutput, ProviderError> {
    let mut cfg = SessionConfig {
        api_base: format!("{scheme}://{}/v1", listener.local_addr().unwrap()),
        provider: "openai-responses".into(),
        auth: "none".into(),
        ..Default::default()
    };
    cfg.extra
        .insert("stream_idle_timeout_ms".into(), json!(idle_ms));
    let cred = ResolvedCredential {
        source: CredentialSource::LocalUnauthenticated,
        token: String::new(),
        is_chatgpt_plan: false,
    };
    timeout(
        Duration::from_secs(8),
        call_provider_with_retries(
            &cfg,
            &cred,
            "",
            &[],
            &Value::Null,
            "session",
            mpsc::unbounded_channel().0,
            on_retry,
            cancel,
        ),
    )
    .await
    .expect("stalled provider outlived the test")
}

async fn request(listener: &TcpListener) -> (TcpStream, Vec<u8>) {
    let mut reader = BufReader::new(listener.accept().await.unwrap().0);
    let mut length = 0;
    loop {
        let mut line = String::new();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = size.trim().parse::<usize>().unwrap();
        }
    }
    assert!(length > 0);
    let mut body = vec![0; length];
    reader.read_exact(&mut body).await.unwrap();
    (reader.into_inner(), body)
}

#[tokio::test]
async fn http_retry_after_replays_identical_body_and_stream_delay_is_cancellable() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cancel = CancellationToken::new();
    let server = async {
        let (mut socket, first) = request(&listener).await;
        let start = Instant::now();
        socket
            .write_all(
                b"HTTP/1.1 429 Rate Limited\r\nRetry-After: 0.25\r\nContent-Length: 0\r\n\r\n",
            )
            .await
            .unwrap();
        drop(socket);
        let (mut socket, second) = request(&listener).await;
        assert!(start.elapsed() >= Duration::from_millis(245));
        assert_eq!(first, second);
        let frame = json!({"type":"response.failed","response":{"error":{
            "code":"rate_limit_exceeded", "retry_after_ms":42000}}});
        socket
            .write_all(format!("{OK}data: {frame}\n\n").as_bytes())
            .await
            .unwrap();
    };
    let client = call(
        &listener,
        "http",
        2000,
        cancel.clone(),
        |n, status, wait, _| {
            assert_eq!(status, Some(429));
            match n {
                1 => assert_eq!(wait, 0.25),
                2 => {
                    assert_eq!(wait, 42.0);
                    cancel.cancel();
                }
                _ => panic!("retry after cancel"),
            }
        },
    );
    let (result, ()) = tokio::join!(client, async {
        timeout(Duration::from_secs(8), server).await.unwrap()
    });
    assert!(matches!(result, Err(ProviderError::Cancelled)));
}

#[tokio::test]
async fn active_stream_outlives_both_timeouts_even_with_quiet_thinking() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = async {
        let (mut socket, _) = request(&listener).await;
        socket.write_all(OK.as_bytes()).await.unwrap();
        for _ in 0..3 {
            for _ in 0..8 {
                sleep(TICK).await;
                socket.write_all(b": thinking\n\n").await.unwrap();
            }
            let part = json!({"type":"response.output_text.delta","delta":"x"});
            socket
                .write_all(format!("data: {part}\n\n").as_bytes())
                .await
                .unwrap();
        }
        socket
            .write_all(format!("data: {END}\n\n").as_bytes())
            .await
            .unwrap();
    };
    let client = call(
        &listener,
        "http",
        220,
        CancellationToken::new(),
        |_, _, _, e| panic!("{e}"),
    );
    let (result, ()) = tokio::join!(client, async {
        timeout(Duration::from_secs(8), server).await.unwrap()
    });
    assert_eq!(result.unwrap().assistant_text, "xxx");
}

#[tokio::test]
async fn sse_comments_and_pings_cannot_hide_a_stalled_reply() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cancel = CancellationToken::new();
    let server = async {
        let (mut socket, _) = request(&listener).await;
        socket.write_all(OK.as_bytes()).await.unwrap();
        let start = Instant::now();
        for _ in 0..32 {
            sleep(TICK).await;
            if socket
                .write_all(b": ping\n\nevent: ping\ndata: {}\n\ndata: {\"type\":\"ping\"}\n\n")
                .await
                .is_err()
            {
                break;
            }
        }
        assert!(start.elapsed() >= Duration::from_millis(600));
    };
    let client = call(&listener, "http", 200, cancel.clone(), |_, _, _, e| {
        assert!(e.contains("timed out waiting for reply data"), "{e}");
        cancel.cancel();
    });
    let (result, ()) = tokio::join!(client, async {
        timeout(Duration::from_secs(8), server).await.unwrap()
    });
    assert!(matches!(result, Err(ProviderError::Cancelled)));
}

#[tokio::test]
async fn silent_websocket_retries_without_reusing_unfinished_tool_calls() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = async {
        let mut first = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        let req = first.next().await.unwrap().unwrap();
        let frame = json!({"type":"response.output_item.done", "output_index":0, "item":{
            "type":"function_call", "name":"bash", "call_id":"partial", "arguments":"{}"}});
        first.send(Message::text(frame.to_string())).await.unwrap();
        let mut second = tokio_tungstenite::accept_async(listener.accept().await.unwrap().0)
            .await
            .unwrap();
        assert_eq!(req, second.next().await.unwrap().unwrap());
        second.send(Message::text(END)).await.unwrap();
    };
    let client = call(
        &listener,
        "ws",
        220,
        CancellationToken::new(),
        |n, status, _, e| {
            assert_eq!((n, status), (1, None));
            assert!(e.contains("timed out waiting for reply data"), "{e}");
        },
    );
    let (result, ()) = tokio::join!(client, async {
        timeout(Duration::from_secs(8), server).await.unwrap()
    });
    assert!(result.unwrap().tool_calls.is_empty());
}

#[tokio::test]
async fn excessive_cooldown_does_not_authorize_an_early_retry() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let server = async {
        let (mut socket, _) = request(&listener).await;
        socket
            .write_all(b"HTTP/1.1 503 Busy\r\nRetry-After: 50000\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
    };
    let client = call(
        &listener,
        "http",
        2000,
        CancellationToken::new(),
        |_, _, _, _| panic!("early retry"),
    );
    let (result, ()) = tokio::join!(client, async {
        timeout(Duration::from_secs(8), server).await.unwrap()
    });
    assert!(matches!(
        result,
        Err(ProviderError::Http { status: 503, .. })
    ));
}

#[tokio::test]
async fn steered_incomplete_is_only_a_boundary_for_an_acknowledged_websocket_continuation() {
    use freehand_core::steering::{Delivery, Steering};
    use freehand_core::ws_responses::{try_openai_responses_ws, WsConnectAttempt};

    for case in [
        "accepted",
        "late_ack",
        "no_final_usage",
        "closed",
        "unrelated",
        "unconfirmed",
        "other_reason",
        "obsolete_tool",
        "unfinished_tool",
    ] {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = SessionConfig {
            api_base: format!("ws://{}/v1", listener.local_addr().unwrap()),
            auth: "none".into(),
            ..Default::default()
        };
        let inbox = Steering::default();
        inbox
            .enqueue("edit".into(), "use violet".into(), vec![])
            .unwrap();
        let server = async {
            let (socket, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let frame = |value: Value| Message::Text(value.to_string().into());
            let _create = socket.next().await.unwrap().unwrap();
            socket
                .send(frame(
                    json!({"type":"response.created","response":{"id":"a"}}),
                ))
                .await
                .unwrap();
            let steer = socket.next().await.unwrap().unwrap().into_text().unwrap();
            assert_eq!(
                serde_json::from_str::<Value>(&steer).unwrap()["previous_response_id"],
                "a"
            );
            let ack = frame(json!({"type":"response.steer.accepted"}));
            if !matches!(case, "late_ack" | "unconfirmed") {
                socket.send(ack.clone()).await.unwrap();
            }
            let reason = if case == "other_reason" {
                "max_output_tokens"
            } else {
                "steered"
            };
            let id = if case == "unrelated" { "wrong" } else { "a" };
            let partial = if case == "obsolete_tool" {
                json!([{"type":"function_call","name":"bash","call_id":"obsolete","status":"completed"}])
            } else {
                json!([])
            };
            let mut events = vec![frame(json!({"type":"response.incomplete","response":{
                "status":"incomplete", "incomplete_details":{"reason":reason},"id":id,
                "output":partial, "usage":{"input_tokens":15,"output_tokens":2}
            }}))];
            if case == "late_ack" {
                events.push(ack);
            }
            if case != "closed" {
                events.push(frame(
                    json!({"type":"response.created","response":{"id":"b"}}),
                ));
                let output = if case == "unfinished_tool" {
                    json!([{"type":"function_call","name":"bash","call_id":"invalid","status":"incomplete"}])
                } else {
                    json!([{"type":"message","role":"assistant","content":[{"type":"output_text","text":"violet"}]}])
                };
                let mut end = json!({"status":"completed","id":"b","output":output});
                if case != "no_final_usage" {
                    end["usage"] = json!({"input_tokens":20,"output_tokens":3});
                }
                events.push(frame(json!({"type":"response.completed","response":end})));
            }
            for event in events {
                if socket.send(event).await.is_err() {
                    break;
                }
            }
            let _ = socket.close(None).await;
        };
        let client = async {
            let cred = ResolvedCredential {
                token: String::new(),
                source: CredentialSource::LocalUnauthenticated,
                is_chatgpt_plan: false,
            };
            try_openai_responses_ws(
                &cfg,
                &cred,
                "",
                &[],
                &Value::Null,
                "session",
                &mpsc::unbounded_channel().0,
                Some(&inbox),
                &CancellationToken::new(),
            )
            .await
        };
        let ((), result) = timeout(Duration::from_secs(5), async {
            tokio::join!(server, client)
        })
        .await
        .unwrap();
        if matches!(case, "accepted" | "late_ack" | "no_final_usage") {
            let WsConnectAttempt::Success(out) = result else {
                panic!("failed to continue: {case}")
            };
            assert!(inbox.delivery("edit") == Some(Delivery::Applied));
            assert_eq!(out.assistant_text, "violet");
            assert_eq!(out.new_transcript_items.len(), 2);
            assert_eq!(
                out.new_transcript_items[0]["content"][0]["text"],
                "use violet"
            );
            let totals = (out.usage.input_tokens, out.usage.output_tokens);
            if case == "no_final_usage" {
                assert_eq!(totals, (15, 2));
                assert_eq!(out.context_input_tokens, 0);
            } else {
                assert_eq!(totals, (35, 5));
                assert_eq!(out.context_input_tokens, 20);
            }
        } else {
            assert!(matches!(result, WsConnectAttempt::Fatal(_)), "{case}");
            assert!(inbox.delivery("edit") != Some(Delivery::Applied), "{case}");
        }
    }
}
