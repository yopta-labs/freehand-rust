//! Measure the production transport against a loopback sink, including lossless tracing.
use freehand_core::auth::{CredentialSource, ResolvedCredential};
use freehand_core::calltrace::{CallTrace, TraceReader};
use freehand_core::config::SessionConfig;
use freehand_core::providers::call_provider_with_options;
use freehand_core::transcript::estimate_items_tokens;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

fn append(items: &mut Vec<Value>, i: usize) {
    items.push(
        json!({"type":"function_call", "name":"bash", "call_id":i.to_string(), "arguments":"{}"}),
    );
    items.push(
        json!({"type":"function_call_output", "call_id":i.to_string(), "output":"x".repeat(4000)}),
    );
}

// Drain without buffering a second copy of the body in the process being measured.
async fn receive(listener: &TcpListener) -> (Instant, Instant, String, usize) {
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut reader = BufReader::new(&mut socket);
    let mut line = String::new();
    reader.read_line(&mut line).await.unwrap();
    let first = Instant::now();
    let mut length = 0;
    loop {
        line.clear();
        assert_ne!(reader.read_line(&mut line).await.unwrap(), 0);
        if line == "\r\n" {
            break;
        }
        if let Some(size) = line.to_ascii_lowercase().strip_prefix("content-length:") {
            length = size.trim().parse::<usize>().unwrap();
        }
    }
    assert!(length > 0);
    let mut buffer = vec![0; 65536];
    let mut digest = Sha256::new();
    let mut left = length;
    while left != 0 {
        let count = left.min(buffer.len());
        reader.read_exact(&mut buffer[..count]).await.unwrap();
        digest.update(&buffer[..count]);
        left -= count;
    }
    let end = Instant::now();
    let body = "data: {\"type\":\"response.completed\",\"response\":{}}\n\n";
    let reply = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
        Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    socket.write_all(reply.as_bytes()).await.unwrap();
    (first, end, hex::encode(digest.finalize()), length)
}

fn median(mut samples: Vec<Duration>) -> Duration {
    samples.sort();
    samples[samples.len() / 2]
}

#[tokio::test]
#[ignore = "manual release benchmark: million-token request, trace, peak RSS and verified replay"]
async fn benchmark_request_preparation() {
    let tmp = tempfile::tempdir().unwrap();
    let mut trace = CallTrace::open_at(tmp.path()).unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let cfg = SessionConfig {
        api_base: format!("http://{}/v1", listener.local_addr().unwrap()),
        provider: "openai-responses".into(),
        auth: "none".into(),
        ..Default::default()
    };
    let cred = ResolvedCredential {
        source: CredentialSource::LocalUnauthenticated,
        token: String::new(),
        is_chatgpt_plan: false,
    };
    let mut items = Vec::new();
    for i in 0..1000 {
        append(&mut items, i);
    }
    let tokens = estimate_items_tokens(&items);
    let (tx, _rx) = mpsc::unbounded_channel();
    let mut arrivals = Vec::new();
    let mut complete = Vec::new();
    let mut requests = Vec::new();
    for i in 0..16 {
        let mut ws_disabled = true;
        let start = Instant::now();
        let (out, (first, end, sha, len)) = tokio::join!(
            call_provider_with_options(
                &cfg,
                &cred,
                "bench",
                &items,
                &Value::Null,
                "bench",
                1,
                Some(&mut trace),
                None,
                &mut ws_disabled,
                tx.clone(),
                |_, _, _, _| panic!("unexpected retry"),
                |_, _| unreachable!(),
                CancellationToken::new()
            ),
            receive(&listener)
        );
        out.unwrap();
        arrivals.push(first - start);
        complete.push(end - start);
        requests.push((sha, len));
        append(&mut items, 1000 + i);
    }
    drop(trace);
    let mut reopen = Vec::new();
    for _ in 0..5 {
        let start = Instant::now();
        let restored = CallTrace::open_at(tmp.path()).unwrap();
        reopen.push(start.elapsed());
        assert_eq!(restored.n, requests.len());
    }
    // Sample before the deliberately exhaustive replay below.
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let peak = status
        .lines()
        .find(|line| line.starts_with("VmHWM:"))
        .unwrap_or("RSS unavailable");
    eprintln!(
        "tokens={tokens} cold={:?} warm={:?} received={:?} reopen={:?} {peak}",
        arrivals[0],
        median(arrivals[1..].to_vec()),
        median(complete[1..].to_vec()),
        median(reopen)
    );
    let reader = TraceReader::open_at(tmp.path()).unwrap();
    for (index, (sha, len)) in requests.iter().enumerate() {
        let n = index + 1;
        assert_eq!(reader.requests[&n]["sha"], sha.as_str());
        assert_eq!(reader.requests[&n]["bytes"], *len);
        assert!(reader.check_request_hash(n).unwrap());
    }
}
