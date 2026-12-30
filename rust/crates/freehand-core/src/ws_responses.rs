use crate::auth::ResolvedCredential;
use crate::config::SessionConfig;
use crate::providers::{
    build_openai_responses_payload, classify_http_error, classify_stream_error,
    finalize_openai_responses_items, header_delay, stream_idle_timeout, ProviderError,
    ProviderTurnOutput, StreamDelta, TokenUsage, KEEPALIVE_GRACE,
};
use crate::request::RequestBody;
use crate::steering::{Delivery, Steering};
use crate::VERSION;
use anyhow::{bail, Result};
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tokio_util::sync::CancellationToken;
use url::Url;

/// Converts an HTTP(S) or WS(S) `api_base` into a `ws://` or `wss://.../responses` endpoint URL.
pub fn http_to_ws_responses_url(api_base: &str) -> Result<String> {
    let trimmed = api_base.trim().trim_end_matches('/');
    let endpoint = if trimmed.ends_with("/responses") {
        trimmed.to_string()
    } else {
        format!("{trimmed}/responses")
    };
    if endpoint.starts_with("wss://") || endpoint.starts_with("ws://") {
        return Ok(endpoint);
    }
    if let Some(rest) = endpoint.strip_prefix("https://") {
        return Ok(format!("wss://{rest}"));
    }
    if let Some(rest) = endpoint.strip_prefix("http://") {
        return Ok(format!("ws://{rest}"));
    }
    bail!("unsupported scheme in api_base for WebSocket Responses: {api_base}");
}

/// Determines whether this `openai-responses` call should attempt WebSocket transport first.
pub fn should_use_ws_responses(
    cfg: &SessionConfig,
    has_steer_rx: bool,
    ws_disabled_for_session: bool,
) -> bool {
    if ws_disabled_for_session || cfg.provider != "openai-responses" {
        return false;
    }
    if cfg.api_base.starts_with("ws://") || cfg.api_base.starts_with("wss://") {
        return true;
    }
    match cfg.extra.get("mid_turn_steering") {
        Some(Value::Bool(false)) => return false,
        Some(Value::String(s))
            if s.eq_ignore_ascii_case("off") || s.eq_ignore_ascii_case("false") =>
        {
            return false;
        }
        Some(Value::Bool(true)) => return true,
        Some(Value::String(s))
            if s.eq_ignore_ascii_case("on") || s.eq_ignore_ascii_case("true") =>
        {
            return true;
        }
        _ => {}
    }
    if !has_steer_rx {
        return false;
    }
    let host = Url::parse(&cfg.api_base)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_lowercase()))
        .unwrap_or_default();
    let slug = cfg
        .model
        .rsplit('/')
        .next()
        .unwrap_or(&cfg.model)
        .to_lowercase();
    let is_gpt6_or_newer = slug
        .strip_prefix("gpt-")
        .and_then(|rest| {
            let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
            digits.parse::<u32>().ok()
        })
        .map(|major| major >= 6)
        .unwrap_or(false);
    host == "api.openai.com" && is_gpt6_or_newer
}

pub enum WsConnectAttempt {
    Success(ProviderTurnOutput),
    /// Connect or WebSocket upgrade failed in a way that warrants graceful HTTPS SSE fallback.
    FallbackToHttp {
        message: String,
        detail: String,
    },
    /// Fatal or retryable API status (401, 429, 5xx) or post-stream error.
    Fatal(ProviderError),
}

/// Executes an OpenAI Responses turn over `wss://.../responses` (or `ws://`), sending `response.create`
/// and forwarding live mid-turn user steer messages (`response.steer`) from the current turn.
#[allow(clippy::too_many_arguments)]
pub async fn try_openai_responses_ws(
    cfg: &SessionConfig,
    cred: &ResolvedCredential,
    system_prompt: &str,
    wire_items: &[Value],
    tool_spec: &Value,
    session_id: &str,
    delta_tx: &mpsc::UnboundedSender<StreamDelta>,
    steering: Option<&Steering>,
    cancel: &CancellationToken,
) -> WsConnectAttempt {
    let mut body = build_openai_responses_payload(cfg, cred, system_prompt, wire_items, tool_spec);
    crate::providers::set_cache_key(&mut body, cfg, session_id);
    set_create_frame(&mut body);
    send_openai_responses_ws(cfg, cred, &body, session_id, delta_tx, steering, cancel).await
}

pub(crate) fn set_create_frame(body: &mut RequestBody) {
    body.reframe(|obj| {
        obj.remove("stream");
        obj.remove("background");
        obj.insert("type".into(), json!("response.create"));
    });
}

// A steered response is an intermediate boundary, not permission to commit its items.
// Only the matching in-flight edit may wait for a continuation on this same socket.
fn is_steered_boundary(kind: &str, response: &Value, id: Option<&str>, phase: Delivery) -> bool {
    matches!(phase, Delivery::Sending | Delivery::Accepted)
        && id.is_some()
        && response["id"]
            .as_str()
            .is_none_or(|ended| Some(ended) == id)
        && response["incomplete_details"]["reason"] == "steered"
        && (response["status"] == "incomplete"
            || (kind == "response.incomplete" && response["status"].is_null()))
}

pub(crate) async fn send_openai_responses_ws(
    cfg: &SessionConfig,
    cred: &ResolvedCredential,
    payload: &RequestBody,
    session_id: &str,
    delta_tx: &mpsc::UnboundedSender<StreamDelta>,
    steering: Option<&Steering>,
    cancel: &CancellationToken,
) -> WsConnectAttempt {
    let ws_url = match http_to_ws_responses_url(&cfg.api_base) {
        Ok(u) => u,
        Err(e) => {
            return WsConnectAttempt::FallbackToHttp {
                message: "WebSocket URL unsupported; falling back to HTTPS SSE.".into(),
                detail: e.to_string(),
            };
        }
    };

    let mut req = match ws_url.as_str().into_client_request() {
        Ok(r) => r,
        Err(e) => {
            return WsConnectAttempt::FallbackToHttp {
                message: "WebSocket request invalid; falling back to HTTPS SSE.".into(),
                detail: e.to_string(),
            };
        }
    };

    {
        let headers = req.headers_mut();
        if let Ok(ua) = HeaderValue::from_str(&format!("freehand-rs/{VERSION}")) {
            headers.insert("User-Agent", ua);
        }
        if cfg.extra.get("prompt_cache_key") != Some(&Value::Bool(false)) {
            if let Ok(sid) = HeaderValue::from_str(session_id) {
                headers.insert("session_id", sid);
            }
        }
        if !cred.token.is_empty() {
            if let Ok(auth) = HeaderValue::from_str(&format!("Bearer {}", cred.token)) {
                headers.insert("Authorization", auth);
            }
        }
    }

    let connect_fut = tokio_tungstenite::connect_async_with_config(req, None, false);
    let ws_res = tokio::select! {
        r = tokio::time::timeout(Duration::from_secs(15), connect_fut) => r,
        _ = cancel.cancelled() => return WsConnectAttempt::Fatal(ProviderError::Cancelled),
    };

    let (mut ws_stream, _resp) = match ws_res {
        Err(_) => {
            return WsConnectAttempt::FallbackToHttp {
                message: "WebSocket handshake timed out; falling back to HTTPS SSE.".into(),
                detail: format!("timed out connecting to {ws_url}"),
            };
        }
        Ok(Err(WsError::Http(http_resp))) => {
            let code = http_resp.status().as_u16();
            let body_str = http_resp
                .body()
                .as_ref()
                .map(|b| String::from_utf8_lossy(b).to_string())
                .unwrap_or_default();
            if code == 401
                || code == 429
                || code >= 500
                || crate::providers::invalid_prompt(&body_str)
            {
                return WsConnectAttempt::Fatal(
                    classify_http_error(code, body_str)
                        .with_retry_after(header_delay(http_resp.headers())),
                );
            }
            return WsConnectAttempt::FallbackToHttp {
                message: format!(
                    "WebSocket mode refused (HTTP {code}); falling back to HTTPS SSE."
                ),
                detail: body_str,
            };
        }
        Ok(Err(other_err)) => {
            return WsConnectAttempt::FallbackToHttp {
                message: "WebSocket connection failed; falling back to HTTPS SSE.".into(),
                detail: other_err.to_string(),
            };
        }
        Ok(Ok(pair)) => pair,
    };

    let create_text = match String::from_utf8(payload.contiguous()) {
        Ok(s) => s,
        Err(e) => return WsConnectAttempt::Fatal(ProviderError::Transport(e.to_string())),
    };
    let idle = stream_idle_timeout(cfg);
    let write = ws_stream.send(Message::Text(create_text.into()));
    let result = tokio::select! {
        _ = cancel.cancelled() => return WsConnectAttempt::Fatal(ProviderError::Cancelled),
        r = tokio::time::timeout(idle.min(Duration::from_secs(15)), write) => r,
    };
    let Ok(result) = result else {
        return WsConnectAttempt::Fatal(ProviderError::idle_timeout());
    };
    if let Err(e) = result {
        return WsConnectAttempt::FallbackToHttp {
            message: "WebSocket closed before sending request; falling back to HTTPS SSE.".into(),
            detail: e.to_string(),
        };
    }

    let mut current_response_id: Option<String> = None;
    // A socket can deliver at most one update per request. Later ones stay in order for the next step.
    let mut live_text = None;
    let mut phase = Delivery::Waiting;
    let mut ack_deadline = None;
    let mut needs_continuation = false;
    let mark = |state| {
        if let Some(inbox) = steering {
            inbox.mark_live(state);
            let _ = delta_tx.send(StreamDelta::SteeringChanged);
        }
    };

    let mut chained_output_items: Vec<Value> = Vec::new();
    let mut current_items_by_idx: BTreeMap<usize, Value> = BTreeMap::new();
    let mut assistant_text = String::new();
    let mut reasoning_text = String::new();
    let mut total_usage = TokenUsage::default();
    let mut context_input_tokens = 0;
    let mut streaming = true;
    let mut silent = tokio::time::Instant::now() + idle;
    let mut stalled = tokio::time::Instant::now() + idle * KEEPALIVE_GRACE;

    loop {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => return WsConnectAttempt::Fatal(ProviderError::Cancelled),
            _ = tokio::time::sleep_until(silent.min(stalled)), if streaming => {
                mark(Delivery::Deferred);
                return WsConnectAttempt::Fatal(ProviderError::idle_timeout());
            }
            text = async { steering.unwrap().claim_live().await },
                if steering.is_some() && streaming && current_response_id.is_some() && phase == Delivery::Waiting => {
                let _ = delta_tx.send(StreamDelta::SteeringChanged);
                let frame = json!({
                    "type": "response.steer", "previous_response_id": current_response_id, "input": text,
                });
                live_text = Some(text);
                phase = Delivery::Sending;
                let send = ws_stream.send(Message::Text(frame.to_string().into()));
                let sent = tokio::select! {
                    _ = cancel.cancelled() => return WsConnectAttempt::Fatal(ProviderError::Cancelled),
                    result = tokio::time::timeout(idle.min(Duration::from_secs(15)), send) => result,
                };
                if !matches!(sent, Ok(Ok(()))) {
                    mark(Delivery::Deferred);
                    return WsConnectAttempt::Fatal(ProviderError::Transport("WebSocket steer write failed".into()));
                }
            }
            _ = async { tokio::time::sleep_until(ack_deadline.unwrap()).await }, if ack_deadline.is_some() => {
                break;
            }
            frame_opt = ws_stream.next() => {
                if !streaming
                    && !matches!(frame_opt, Some(Ok(Message::Text(_) | Message::Ping(_) | Message::Pong(_))))
                {
                    break;
                }
                let Some(frame_res) = frame_opt else {
                    return WsConnectAttempt::Fatal(ProviderError::Transport(
                        "WebSocket closed before response completed".into()
                    ));
                };
                let msg = match frame_res {
                    Ok(m) => m,
                    Err(e) => {
                        return WsConnectAttempt::Fatal(ProviderError::Transport(format!(
                            "WebSocket stream error: {e}"
                        )));
                    }
                };
                silent = tokio::time::Instant::now() + idle;
                match msg {
                    // Tungstenite queues the pong and flushes it on the next read, inside the timeout.
                    Message::Ping(_) | Message::Pong(_) => {}
                    Message::Close(_) => {
                        return WsConnectAttempt::Fatal(ProviderError::Transport(
                            "WebSocket closed by server before response completed".into()
                        ));
                    }
                    Message::Text(txt) => {
                        let Ok(ev) = serde_json::from_str::<Value>(&txt) else {
                            continue;
                        };
                        let ev_type = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
                        if ev_type.starts_with("response.") && ev_type != "response.ping" {
                            stalled = tokio::time::Instant::now() + idle * KEEPALIVE_GRACE;
                        }
                        let mut ended = false;

                        match ev_type {
                            "response.steer.accepted" if phase == Delivery::Sending => {
                                phase = Delivery::Accepted;
                                mark(phase);
                            }
                            "response.steer.failed" if matches!(phase, Delivery::Sending | Delivery::Accepted) => {
                                if crate::providers::invalid_prompt(&txt) {
                                    return WsConnectAttempt::Fatal(classify_stream_error(&ev));
                                }
                                phase = Delivery::Deferred;
                                mark(phase);
                            }
                            "response.created" => {
                                let id = ev.pointer("/response/id").and_then(Value::as_str);
                                if id.is_some() && id == current_response_id.as_deref() {
                                    continue;
                                }
                                if needs_continuation && (phase != Delivery::Accepted || id.is_none()) {
                                    break;
                                }
                                if phase == Delivery::Accepted && id.is_some() {
                                    needs_continuation = false;
                                    chained_output_items.push(json!({
                                        "type": "message", "role": "user",
                                        "content": [{ "type": "input_text", "text": live_text }]
                                    }));
                                    // Commit only after the continuation itself succeeds.
                                    phase = Delivery::Applied;
                                    ack_deadline = None;
                                }
                                current_response_id = id.map(str::to_owned);
                                current_items_by_idx.clear();
                                streaming = true;
                            }
                            "response.output_text.delta" => {
                                if let Some(d) = ev.get("delta").and_then(|d| d.as_str()) {
                                    assistant_text.push_str(d);
                                    let _ = delta_tx.send(StreamDelta::Text(d.to_string()));
                                }
                            }
                            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                                if let Some(d) = ev.get("delta").and_then(|d| d.as_str()) {
                                    reasoning_text.push_str(d);
                                    let _ = delta_tx.send(StreamDelta::Reasoning(d.to_string()));
                                }
                            }
                            "response.output_item.done" => {
                                let idx = ev
                                    .get("output_index")
                                    .and_then(|i| i.as_u64())
                                    .unwrap_or(current_items_by_idx.len() as u64)
                                    as usize;
                                if let Some(item) = ev.get("item") {
                                    current_items_by_idx.insert(idx, item.clone());
                                }
                                let _ = delta_tx.send(StreamDelta::BlockEnd);
                            }
                            "response.completed" | "response.incomplete" => {
                                let response = &ev["response"];
                                if needs_continuation {
                                    break;
                                }
                                if is_steered_boundary(ev_type, response, current_response_id.as_deref(), phase) {
                                    needs_continuation = true;
                                    ack_deadline = Some(tokio::time::Instant::now() + idle);
                                } else if let Err(err) = crate::providers::check_response_end(ev_type, response) {
                                    return WsConnectAttempt::Fatal(err);
                                }
                                if let Some(resp_obj) = ev.get("response") {
                                    if current_items_by_idx.is_empty() {
                                        if let Some(arr) = resp_obj.get("output").and_then(|o| o.as_array()) {
                                            for (i, it) in arr.iter().enumerate() {
                                                current_items_by_idx.insert(i, it.clone());
                                            }
                                        }
                                    }
                                    // A continuation reuses the same prefix. Counting it twice can
                                    // trigger compaction even though the context still fits.
                                    context_input_tokens = resp_obj.pointer("/usage/input_tokens")
                                        .and_then(Value::as_u64).unwrap_or(0);
                                    if let Some(u) = resp_obj.get("usage") {
                                        total_usage.input_tokens += context_input_tokens;
                                        total_usage.cached_tokens += u
                                            .get("input_tokens_details")
                                            .and_then(|d| d.get("cached_tokens"))
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                        total_usage.output_tokens += u
                                            .get("output_tokens")
                                            .and_then(|v| v.as_u64())
                                            .unwrap_or(0);
                                    }
                                }
                                chained_output_items.extend(
                                    std::mem::take(&mut current_items_by_idx).into_values(),
                                );
                                streaming = false;
                                ended = true;
                            }
                            "response.failed" | "error" => {
                                return WsConnectAttempt::Fatal(classify_stream_error(&ev));
                            }
                            _ => {}
                        }

                        if !streaming && (ended || ev_type.starts_with("response.steer.")) {
                            let has_tool_calls = chained_output_items.iter().any(|it| {
                                it.get("type").and_then(|t| t.as_str()) == Some("function_call")
                            });
                            if has_tool_calls || !matches!(phase, Delivery::Sending | Delivery::Accepted) {
                                break;
                            }
                            // Some servers complete the original response but never acknowledge the steer.
                            ack_deadline.get_or_insert_with(|| {
                                tokio::time::Instant::now() + Duration::from_secs(3)
                            });
                        }
                    }
                    _ => {}
                }
            }
        }
    }

    let _ = tokio::time::timeout(Duration::from_secs(1), ws_stream.close(None)).await;
    if matches!(phase, Delivery::Accepted | Delivery::Sending) {
        mark(Delivery::Deferred);
    }
    if needs_continuation {
        return WsConnectAttempt::Fatal(ProviderError::InvalidResponse(
            "steered response ended without a confirmed continuation".into(),
        ));
    }
    match finalize_openai_responses_items(
        chained_output_items,
        assistant_text,
        reasoning_text,
        total_usage,
        delta_tx,
    ) {
        Ok(mut out) => {
            out.context_input_tokens = context_input_tokens;
            if phase == Delivery::Applied {
                mark(Delivery::Applied);
            }
            WsConnectAttempt::Success(out)
        }
        Err(err) => WsConnectAttempt::Fatal(err),
    }
}
