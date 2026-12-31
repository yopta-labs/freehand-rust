mod effort;
mod retry;
use crate::auth::{cloud_endpoint, CloudEndpoint, ResolvedCredential};
use crate::calltrace::CallTrace;
use crate::cloud_providers::{
    send_azure_claude, send_azure_openai, send_bedrock_anthropic, send_bedrock_openai,
    send_copilot_chat, send_vertex_claude, send_vertex_gemini_chat,
};
use crate::config::SessionConfig;
use crate::request::RequestBody;
use crate::steering::Steering;
use crate::timings;
use crate::ws_responses::{send_openai_responses_ws, should_use_ws_responses, WsConnectAttempt};
use crate::VERSION;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::time::{Duration, Instant};
use thiserror::Error;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone)]
pub enum StreamDelta {
    Text(String),
    Reasoning(String),
    BlockEnd,
    SteeringChanged,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TokenUsage {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub cache_write_tokens: u64,
    pub output_tokens: u64,
    pub direct_cost_usd: Option<f64>,
    #[serde(default)]
    pub is_byok: bool,
}

impl TokenUsage {
    fn chat_cost(&mut self, usage: &Value) {
        if usage.get("cost").is_none() && usage.get("is_byok").is_none() {
            return;
        }
        self.is_byok = usage["is_byok"] == true;
        let dollars = |v: &Value| v.as_f64().filter(|n| n.is_finite() && *n >= 0.0);
        let fee = dollars(&usage["cost"]);
        // BYOK reports the router fee, not the bill. Fall back to token pricing if the split is incomplete.
        self.direct_cost_usd = if self.is_byok {
            dollars(&usage["cost_details"]["upstream_inference_cost"])
                .map(|cost| cost + fee.unwrap_or_default())
                .filter(|total| total.is_finite())
        } else {
            fee
        };
    }

    // WS steering chains can have several response boundaries. Bill all reported tokens, use only
    // the final input as context, and never present a partial cache counter as a complete hit rate.
    pub(crate) fn add_response(&mut self, response: &Value) -> u64 {
        let usage = &response["usage"];
        let input = usage["input_tokens"].as_u64();
        let cached = usage["input_tokens_details"]["cached_tokens"].as_u64();
        timings::cache_reported(input.zip(cached).is_some_and(|(total, hits)| hits <= total));
        self.input_tokens += input.unwrap_or(0);
        self.cached_tokens += cached.unwrap_or(0);
        self.output_tokens += usage["output_tokens"].as_u64().unwrap_or(0);
        input.unwrap_or(0)
    }
}

#[derive(Debug, Clone)]
pub struct ProviderTurnOutput {
    pub new_transcript_items: Vec<Value>,
    pub assistant_text: String,
    pub reasoning_text: String,
    pub tool_calls: Vec<ToolCallRequest>,
    /// Input of the final response only. Usage includes all responses in a live steer chain.
    pub context_input_tokens: u64,
    pub usage: TokenUsage,
}

#[derive(Debug, Error)]
pub enum ProviderError {
    #[error("interrupted")]
    Cancelled,
    #[error("The provider rejected the prompt (invalid_prompt). Review your request and context before resubmitting.")]
    InvalidPrompt { status: u16, body: String },
    #[error("API rejected transcript (HTTP {status}): {body}")]
    TranscriptRejected { status: u16, body: String },
    #[error("HTTP {status}: {body}")]
    Http {
        status: u16,
        body: String,
        retryable: bool,
        stream: bool,
        retry_after: Option<Duration>,
    },
    #[error("Invalid provider response: {0}")]
    InvalidResponse(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("connection error: {0}")]
    Connection(String),
    #[error("request error: {0}")]
    Request(String),
}

impl ProviderError {
    pub(crate) fn with_retry_after(mut self, delay: Option<Duration>) -> Self {
        if let Self::Http {
            retry_after,
            retryable: true,
            ..
        } = &mut self
        {
            *retry_after = delay.or(*retry_after);
        }
        self
    }

    pub(crate) fn from_http(err: reqwest::Error) -> Self {
        Self::Transport(err.without_url().to_string())
    }

    pub(crate) fn idle_timeout() -> Self {
        Self::Transport("provider stream timed out waiting for reply data".into())
    }
}

pub(crate) fn stream_idle_timeout(cfg: &SessionConfig) -> Duration {
    Duration::from_millis(
        cfg.extra
            .get("stream_idle_timeout_ms")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0)
            .unwrap_or(300_000)
            .min(86_400_000),
    )
}

// A thinking model can send only heartbeats for a while. A proxy can do so forever.
pub(crate) const KEEPALIVE_GRACE: u32 = 4;

pub(crate) fn is_ping(data: &[u8]) -> bool {
    data.windows(6).any(|s| s == br#""ping""#)
        && serde_json::from_slice::<Value>(data).is_ok_and(|v| v["type"] == "ping")
}

fn client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(30))
        .user_agent(format!("freehand-rs/{VERSION}"))
}

pub fn http_client() -> Result<reqwest::Client> {
    Ok(client_builder().timeout(Duration::from_secs(600)).build()?)
}

fn seconds(value: f64) -> Option<Duration> {
    if !value.is_finite() || value < 0.0 {
        return None;
    }
    Some(Duration::try_from_secs_f64(value).unwrap_or(Duration::MAX))
}

fn retry_after(value: &str) -> Option<Duration> {
    let value = value.trim();
    if let Ok(n) = value.parse::<f64>() {
        return seconds(n);
    }
    let date = chrono::DateTime::parse_from_rfc2822(value).ok()?;
    Some(
        date.signed_duration_since(chrono::Utc::now())
            .to_std()
            .unwrap_or_default(),
    )
}

pub(crate) fn header_delay(headers: &reqwest::header::HeaderMap) -> Option<Duration> {
    retry_after(headers.get("retry-after")?.to_str().ok()?)
}

fn body_delay(error: &Value) -> Option<Duration> {
    let ms = &error["retry_after_ms"];
    seconds(ms.as_f64().or_else(|| ms.as_str()?.parse().ok())? / 1000.)
}

pub(crate) async fn send_model_request(
    request: reqwest::RequestBuilder,
    cfg: &SessionConfig,
    cancel: &CancellationToken,
) -> Result<reqwest::Response, ProviderError> {
    let idle = stream_idle_timeout(cfg);
    timings::dispatch();
    let resp = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        r = tokio::time::timeout(idle, request.send()) =>
            r.map_err(|_| ProviderError::Request("timed out waiting for response headers".into()))?
             .map_err(|e| {
                 let connect = e.is_connect();
                 let mut cause = std::error::Error::source(&e);
                 let mut tls_error = false;
                 while let Some(err) = cause {
                     let message = err.to_string().to_ascii_lowercase();
                     tls_error |= ["certificate", "tls", "ssl"].iter().any(|s| message.contains(s));
                     cause = err.source();
                 }
                 let message = e.without_url().to_string();
                 if connect && !tls_error {
                     ProviderError::Connection(message)
                 } else {
                     ProviderError::Request(message)
                 }
             })?,
    };
    timings::headers();
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status().as_u16();
    let delay = header_delay(resp.headers());
    let body = tokio::select! {
        _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
        r = tokio::time::timeout(idle, resp.text()) => r.ok().and_then(Result::ok).unwrap_or_default(),
    };
    Err(classify_http_error(status, body).with_retry_after(delay))
}

/// Calls the configured LLM provider with exponential backoff retries (100% backward-compatible entry point).
#[allow(clippy::too_many_arguments)]
pub async fn call_provider_with_retries(
    cfg: &SessionConfig,
    cred: &ResolvedCredential,
    system_prompt: &str,
    wire_items: &[Value],
    tool_spec: &Value,
    session_id: &str,
    delta_tx: mpsc::UnboundedSender<StreamDelta>,
    on_retry: impl Fn(u32, Option<u16>, f64, &str),
    cancel: CancellationToken,
) -> std::result::Result<ProviderTurnOutput, ProviderError> {
    let mut ws_disabled = false;
    call_provider_with_options(
        cfg,
        cred,
        system_prompt,
        wire_items,
        tool_spec,
        session_id,
        0,
        None,
        None,
        &mut ws_disabled,
        delta_tx,
        on_retry,
        |_, _| {},
        cancel,
    )
    .await
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResolvedRoute {
    OpenAiResponses,
    OpenAiChat,
    Anthropic,
    Copilot,
    BedrockAnthropic,
    BedrockOpenAi,
    AzureOpenAi,
    AzureClaude,
    VertexGemini,
    VertexClaude,
}

fn resolve_provider_route(cfg: &SessionConfig) -> ResolvedRoute {
    let endpoint = cloud_endpoint(&cfg.api_base);
    match cfg.provider.as_str() {
        "copilot" => ResolvedRoute::Copilot,
        "bedrock" => ResolvedRoute::BedrockAnthropic,
        "bedrock-openai" => ResolvedRoute::BedrockOpenAi,
        "azure" => ResolvedRoute::AzureOpenAi,
        "azure-claude" => ResolvedRoute::AzureClaude,
        "vertex" => ResolvedRoute::VertexGemini,
        "vertex-claude" => ResolvedRoute::VertexClaude,
        "openai-responses" => {
            if endpoint == Some(CloudEndpoint::Azure) {
                ResolvedRoute::AzureOpenAi
            } else {
                ResolvedRoute::OpenAiResponses
            }
        }
        "anthropic" => {
            if endpoint == Some(CloudEndpoint::Bedrock) {
                ResolvedRoute::BedrockAnthropic
            } else if endpoint == Some(CloudEndpoint::AzureClaude) {
                ResolvedRoute::AzureClaude
            } else if cfg.auth == "google" || endpoint == Some(CloudEndpoint::Vertex) {
                ResolvedRoute::VertexClaude
            } else {
                ResolvedRoute::Anthropic
            }
        }
        _ => {
            if endpoint == Some(CloudEndpoint::Bedrock) {
                ResolvedRoute::BedrockOpenAi
            } else if endpoint == Some(CloudEndpoint::Azure) {
                ResolvedRoute::AzureOpenAi
            } else if cfg.auth == "google" || endpoint == Some(CloudEndpoint::Vertex) {
                ResolvedRoute::VertexGemini
            } else {
                ResolvedRoute::OpenAiChat
            }
        }
    }
}

// Standalone callers can still pass a single definition. Null means no tools (summaries, suggestions).
fn tool_definitions(spec: &Value) -> &[Value] {
    match spec {
        Value::Array(tools) => tools,
        Value::Null => &[],
        _ => std::slice::from_ref(spec),
    }
}

pub(crate) fn build_request(
    route: ResolvedRoute,
    cfg: &SessionConfig,
    cred: &ResolvedCredential,
    system_prompt: &str,
    wire_items: &[Value],
    tool_spec: &Value,
) -> RequestBody {
    let mut body = match route {
        ResolvedRoute::OpenAiResponses => {
            build_openai_responses_payload(cfg, cred, system_prompt, wire_items, tool_spec)
        }
        ResolvedRoute::AzureOpenAi
            if cfg.provider != "openai-chat"
                && cfg.extra.get("azure_mode").and_then(Value::as_str) != Some("chat") =>
        {
            build_openai_responses_payload(cfg, cred, system_prompt, wire_items, tool_spec)
        }
        ResolvedRoute::Anthropic
        | ResolvedRoute::BedrockAnthropic
        | ResolvedRoute::AzureClaude
        | ResolvedRoute::VertexClaude => {
            build_anthropic_payload(cfg, system_prompt, wire_items, tool_spec)
        }
        ResolvedRoute::OpenAiChat
        | ResolvedRoute::Copilot
        | ResolvedRoute::BedrockOpenAi
        | ResolvedRoute::AzureOpenAi
        | ResolvedRoute::VertexGemini => {
            build_openai_chat_payload(cfg, system_prompt, wire_items, tool_spec)
        }
    };
    if let Some(name) = cfg.deployment() {
        body.reframe(|obj| {
            obj.insert("model".into(), json!(name));
        });
    }
    // Trace the final provider-specific envelope, not an approximation built for diagnostics.
    match route {
        ResolvedRoute::Copilot if cfg.model == "auto" => body.reframe(|obj| {
            obj.insert("model".into(), json!("gpt-4.1"));
        }),
        ResolvedRoute::BedrockAnthropic if cred.token.is_empty() => body.reframe(|obj| {
            obj.remove("model");
            obj.remove("stream");
            obj.insert("anthropic_version".into(), json!("bedrock-2023-05-31"));
        }),
        ResolvedRoute::VertexClaude => body.reframe(|obj| {
            obj.remove("model");
            obj.insert("anthropic_version".into(), json!("vertex-2023-10-16"));
        }),
        _ => {}
    }
    body
}

/// Full-featured provider dispatcher supporting WebSocket Responses + mid-turn steering + HTTPS SSE fallback,
/// cloud providers (Copilot, Bedrock SigV4/Bearer, Azure, Vertex AI), and lossless `CallTrace` recording.
#[allow(clippy::too_many_arguments)]
pub async fn call_provider_with_options(
    cfg: &SessionConfig,
    cred: &ResolvedCredential,
    system_prompt: &str,
    wire_items: &[Value],
    tool_spec: &Value,
    session_id: &str,
    turn: u64,
    mut trace: Option<&mut CallTrace>,
    steering: Option<&Steering>,
    ws_disabled: &mut bool,
    delta_tx: mpsc::UnboundedSender<StreamDelta>,
    on_retry: impl Fn(u32, Option<u16>, f64, &str),
    mut on_transport_fallback: impl FnMut(&str, &str),
    cancel: CancellationToken,
) -> std::result::Result<ProviderTurnOutput, ProviderError> {
    let idle = stream_idle_timeout(cfg);
    let client = client_builder()
        .read_timeout(idle)
        .build()
        .map_err(ProviderError::from_http)?;
    crate::runtime_settings::validate_limits(&cfg.extra)
        .map_err(|e| ProviderError::InvalidResponse(e.to_string()))?;
    let mut retries = retry::Retries::default();
    let route = resolve_provider_route(cfg);
    if cancel.is_cancelled() {
        return Err(ProviderError::Cancelled);
    }
    let mut body = build_request(route, cfg, cred, system_prompt, wire_items, tool_spec);
    set_cache_key(&mut body, cfg, session_id);
    let mut ws = route == ResolvedRoute::OpenAiResponses
        && should_use_ws_responses(cfg, steering.is_some(), *ws_disabled);
    if ws {
        crate::ws_responses::set_create_frame(&mut body);
    }
    loop {
        if cancel.is_cancelled() {
            return Err(ProviderError::Cancelled);
        }
        timings::begin(ws);
        let req_trace_n = trace
            .as_mut()
            .and_then(|tr| tr.record_encoded(&body, turn).ok());
        let call_started = Instant::now();
        let res = match route {
            ResolvedRoute::OpenAiResponses if ws => {
                match send_openai_responses_ws(
                    cfg, cred, &body, session_id, &delta_tx, steering, &cancel,
                )
                .await
                {
                    WsConnectAttempt::Success(out) => Ok(out),
                    WsConnectAttempt::Fatal(err) => Err(err),
                    WsConnectAttempt::FallbackToHttp { message, detail } => {
                        if let (Some(tr), Some(n)) = (&mut trace, req_trace_n) {
                            let _ = tr.record_response_err(
                                n,
                                call_started.elapsed().as_secs_f64(),
                                None,
                                &message,
                            );
                        }
                        timings::finish(None);
                        ws = false;
                        *ws_disabled = true;
                        on_transport_fallback(&message, &detail);
                        body.reframe(|obj| {
                            obj.remove("type");
                            obj.insert("stream".into(), json!(true));
                        });
                        continue;
                    }
                }
            }
            ResolvedRoute::OpenAiResponses => {
                call_openai_responses(&client, cfg, cred, &body, session_id, &delta_tx, &cancel)
                    .await
            }
            ResolvedRoute::Anthropic => {
                call_anthropic_messages(&client, cfg, cred, &body, &delta_tx, &cancel).await
            }
            ResolvedRoute::Copilot => {
                send_copilot_chat(
                    &client, cfg, cred, wire_items, &body, session_id, &delta_tx, &cancel,
                )
                .await
            }
            ResolvedRoute::BedrockAnthropic => {
                send_bedrock_anthropic(&client, cfg, cred, &body, &delta_tx, &cancel).await
            }
            ResolvedRoute::BedrockOpenAi => {
                send_bedrock_openai(&client, cfg, cred, &body, &delta_tx, &cancel).await
            }
            ResolvedRoute::AzureOpenAi => {
                send_azure_openai(&client, cfg, cred, &body, session_id, &delta_tx, &cancel).await
            }
            ResolvedRoute::AzureClaude => {
                send_azure_claude(&client, cfg, cred, &body, &delta_tx, &cancel).await
            }
            ResolvedRoute::VertexGemini => {
                send_vertex_gemini_chat(&client, cfg, cred, &body, &delta_tx, &cancel).await
            }
            ResolvedRoute::VertexClaude => {
                send_vertex_claude(&client, cfg, cred, &body, &delta_tx, &cancel).await
            }
            ResolvedRoute::OpenAiChat => {
                let resp = send_openai_chat(&client, cfg, cred, &body, session_id, &cancel).await;
                match resp {
                    Ok(resp) => {
                        parse_openai_chat_sse_response(resp, idle, &delta_tx, &cancel).await
                    }
                    // Only retry a rejected HTTP envelope, never a partial SSE reply.
                    Err(ProviderError::Http {
                        status: 400,
                        body: detail,
                        ..
                    }) if body.frame.get("stream_options").is_some()
                        && detail.contains("stream_options")
                        && !crate::compaction::context_overflow_message(&detail.to_lowercase()) =>
                    {
                        if let (Some(tr), Some(n)) = (&mut trace, req_trace_n) {
                            let _ = tr.record_response_err(
                                n,
                                call_started.elapsed().as_secs_f64(),
                                Some(400),
                                &detail,
                            );
                        }
                        timings::finish(None);
                        body.reframe(|obj| {
                            obj.remove("stream_options");
                        });
                        continue;
                    }
                    Err(err) => Err(err),
                }
            }
        };
        timings::finish(res.as_ref().ok().map(|out| &out.usage));
        let latency_s = call_started.elapsed().as_secs_f64();
        match res {
            Ok(out) => {
                if let (Some(ref mut tr), Some(n)) = (&mut trace, req_trace_n) {
                    let _ =
                        tr.record_response_ok(n, latency_s, &out.new_transcript_items, &out.usage);
                }
                return Ok(out);
            }
            Err(ProviderError::Cancelled) => {
                if let (Some(ref mut tr), Some(n)) = (&mut trace, req_trace_n) {
                    let _ = tr.record_response_err(n, latency_s, None, "interrupted");
                }
                return Err(ProviderError::Cancelled);
            }
            Err(ProviderError::TranscriptRejected { status, body }) => {
                if let (Some(ref mut tr), Some(n)) = (&mut trace, req_trace_n) {
                    let _ = tr.record_response_err(n, latency_s, Some(status), &body);
                }
                return Err(ProviderError::TranscriptRejected { status, body });
            }
            Err(err) => {
                let (retryable, status, detail) = match &err {
                    ProviderError::Http {
                        status,
                        body,
                        retryable,
                        ..
                    } => (*retryable, Some(*status), body.clone()),
                    ProviderError::InvalidPrompt { status, body } => {
                        (false, Some(*status), body.clone())
                    }
                    ProviderError::Transport(msg)
                    | ProviderError::Connection(msg)
                    | ProviderError::Request(msg) => (true, None, msg.clone()),
                    _ => (false, None, err.to_string()),
                };
                if let (Some(ref mut tr), Some(n)) = (&mut trace, req_trace_n) {
                    let _ = tr.record_response_err(n, latency_s, status, &detail);
                }
                if !retryable {
                    return Err(err);
                }
                let Some((attempt, wait)) = retries.next(cfg, &err) else {
                    return Err(err);
                };
                on_retry(attempt, status, wait.as_secs_f64(), &detail);
                tokio::select! {
                    _ = tokio::time::sleep(wait) => {}
                    _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                }
            }
        }
    }
}

fn tool_pair_error(lower: &str) -> bool {
    lower.contains("no tool call found") || lower.contains("no tool output found")
}

/// HTTP 200 can still carry an error in the stream. Responses uses both top-level
/// `error` frames and `response.failed` envelopes; status may also be a string.
pub(crate) fn classify_stream_error(event: &Value) -> ProviderError {
    let error = event
        .pointer("/response/error")
        .filter(|v| !v.is_null())
        .or_else(|| event.get("error"))
        .unwrap_or(event);
    let status = [
        &event["status"],
        &event["status_code"],
        &error["status"],
        &error["status_code"],
        &error["code"],
    ]
    .into_iter()
    .find_map(|value| {
        value
            .as_u64()
            .or_else(|| value.as_str()?.parse().ok())
            .filter(|n| (400..=599).contains(n))
            .map(|n| n as u16)
    });
    let body = event.to_string();
    let status = status.unwrap_or_else(|| {
        for kind in [&error["code"], &error["type"]] {
            match kind.as_str().unwrap_or("") {
                "rate_limit_error" | "rate_limit_exceeded" | "insufficient_quota" => return 429,
                "overloaded_error" => return 529,
                "authentication_error" | "invalid_api_key" => return 401,
                "permission_error" => return 403,
                "not_found_error" => return 404,
                "invalid_request_error"
                | "invalid_prompt"
                | "validation_error"
                | "context_length_exceeded" => return 400,
                _ => {}
            }
        }
        if tool_pair_error(&body.to_lowercase()) {
            400
        } else {
            500
        }
    });
    let delay = event["headers"]
        .as_object()
        .and_then(|headers| {
            let (_, val) = headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("retry-after"))?;
            retry_after(val.as_str()?)
        })
        .or_else(|| body_delay(error));
    let mut err = classify_http_error(status, body).with_retry_after(delay);
    if let ProviderError::Http { stream, .. } = &mut err {
        *stream = true;
    }
    err
}

// A policy rejection is terminal even when a proxy wraps it in a 5xx or points at `input`.
// Do not match incidental text in a diagnostic or an echoed prompt.
pub(crate) fn invalid_prompt(body: &str) -> bool {
    body.contains("invalid_prompt")
        && serde_json::from_str::<Value>(body).is_ok_and(|event| {
            [&event, &event["error"], &event["response"]["error"]]
                .iter()
                .any(|e| e["code"] == "invalid_prompt")
        })
}

pub(crate) fn classify_http_error(status: u16, body: String) -> ProviderError {
    if invalid_prompt(&body) {
        return ProviderError::InvalidPrompt { status, body };
    }
    let lower = body.to_lowercase();
    if crate::compaction::context_overflow_message(&lower) {
        return ProviderError::Http {
            status,
            body,
            retryable: false,
            stream: false,
            retry_after: None,
        };
    }
    // An unsupported model/parameter is not a reason to discard an edited history.
    let input_error = matches!(status, 400 | 422)
        && ([
            "messages[",
            "input[",
            "messages.",
            "tool_call_id",
            "tool_calls",
            "tool_use",
            "tool_result",
        ]
        .iter()
        .any(|marker| lower.contains(marker))
            || serde_json::from_str::<Value>(&lower).is_ok_and(|event| {
                [&event, &event["error"], &event["response"]["error"]]
                    .iter()
                    .any(|e| matches!(e["param"].as_str(), Some("input" | "messages")))
            }));
    if tool_pair_error(&lower) || input_error {
        return ProviderError::TranscriptRejected { status, body };
    }
    let retryable = matches!(status, 408 | 409 | 425 | 429 | 500 | 502 | 503 | 504 | 529)
        && ![
            "insufficient_quota",
            "billing_hard_limit_reached",
            "invalid_api_key",
            "authentication_error",
            "insufficient_balance",
        ]
        .iter()
        .any(|s| lower.contains(s));
    let retry_after = if retryable && body.contains("retry_after_ms") {
        serde_json::from_str::<Value>(&body)
            .ok()
            .and_then(|v| body_delay(&v["error"]).or_else(|| body_delay(&v)))
    } else {
        None
    };
    ProviderError::Http {
        status,
        body,
        retryable,
        stream: false,
        retry_after,
    }
}

// Server-owned top-level fields cannot be replayed after an edit. Filter while
// serializing so even a multi-megabyte tool result can stay borrowed.
struct ResponseInput<'a>(&'a Value);

impl Serialize for ResponseInput<'_> {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self.0.as_object() {
            Some(obj) => serializer.collect_map(
                obj.iter()
                    .filter(|(k, _)| !matches!(k.as_str(), "id" | "status")),
            ),
            None => self.0.serialize(serializer),
        }
    }
}

fn direct_openai(cfg: &SessionConfig) -> bool {
    matches!(cfg.provider.as_str(), "openai-responses" | "openai-chat")
        && cfg.api_base.trim_end_matches('/') == "https://api.openai.com/v1"
        && cfg.extra.get("gateway").is_none_or(Value::is_null)
        && cfg.extra.get("prompt_cache_key") != Some(&Value::Bool(false))
}

pub(crate) fn set_cache_key(body: &mut RequestBody, cfg: &SessionConfig, session_id: &str) {
    if direct_openai(cfg) && !session_id.is_empty() {
        body.reframe(|frame| {
            frame.insert("prompt_cache_key".into(), json!(session_id));
        });
    }
}

pub(crate) fn build_openai_responses_payload(
    cfg: &SessionConfig,
    cred: &ResolvedCredential,
    system_prompt: &str,
    wire_items: &[Value],
    tool_spec: &Value,
) -> RequestBody {
    // Astra places top-level instructions after the last cacheable item. Keep the
    // stable prefix on the wire only. Summaries and suggestions have no tools.
    let prefix = (direct_openai(cfg)
        && cfg.model == "gpt-6.3-astra"
        && !system_prompt.is_empty()
        && !tool_spec.is_null()
        && cfg.reasoning_effort != "persistent")
        .then(|| {
            json!({"type":"message", "role":"developer",
            "content":[{"type":"input_text", "text":system_prompt}]})
        });
    let clean_input = prefix
        .iter()
        .chain(wire_items)
        .filter(|item| {
            item["type"] != "reasoning"
                || item["encrypted_content"]
                    .as_str()
                    .is_some_and(|s| !s.is_empty())
        })
        .map(ResponseInput);
    let mut payload = json!({
        "model": cfg.model,
        "instructions": if prefix.is_some() { "" } else { system_prompt },
        "input": null,
        "store": false,
        "include": ["reasoning.encrypted_content"],
        "stream": true,
    });

    if !tool_spec.is_null() {
        payload["tools"] = json!(tool_definitions(tool_spec));
        payload["parallel_tool_calls"] = json!(true);
    }

    if !cfg.reasoning_effort.is_empty() && cfg.reasoning_effort != "none" {
        payload["reasoning"] = json!({
            "effort": cfg.reasoning_effort,
            "summary": "auto"
        });
    }
    if let Some(tier) = cfg
        .extra
        .get("service_tier")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
    {
        payload["service_tier"] = json!(tier);
    }
    if !cred.is_chatgpt_plan {
        if let Some(max_out) = cfg.max_output_tokens {
            payload["max_output_tokens"] = json!(max_out);
        }
    }
    RequestBody::new(payload, "input", clean_input)
}

// A done item is not permission to run it: the enclosing response can still be incomplete.
pub(crate) fn check_response_end(kind: &str, response: &Value) -> Result<(), ProviderError> {
    if kind == "response.completed"
        && matches!(response["status"].as_str(), None | Some("completed"))
    {
        return Ok(());
    }
    let reason = response["incomplete_details"]["reason"]
        .as_str()
        .unwrap_or("unknown reason");
    if crate::compaction::context_overflow_message(&reason.to_lowercase()) {
        return Err(classify_http_error(400, reason.to_owned()));
    }
    Err(ProviderError::InvalidResponse(format!(
        "incomplete response ({reason})"
    )))
}

pub(crate) fn finalize_openai_responses_items(
    items: Vec<Value>,
    mut assistant_text: String,
    reasoning_text: String,
    usage: TokenUsage,
    completed_tx: &mpsc::UnboundedSender<StreamDelta>,
) -> Result<ProviderTurnOutput, ProviderError> {
    let mut calls = std::collections::HashMap::new();
    let mut new_items = Vec::new();
    let mut tool_calls = Vec::new();
    let mut message_text = String::new();
    for mut item in items {
        let item_type = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
        if item_type == "function_call" {
            if !matches!(item["status"].as_str(), None | Some("completed")) {
                return Err(ProviderError::InvalidResponse(
                    "incomplete function call".into(),
                ));
            }
            let call_id = item["call_id"]
                .as_str()
                .filter(|s| !s.is_empty())
                .or_else(|| item["id"].as_str().filter(|s| !s.is_empty()))
                .ok_or_else(|| ProviderError::InvalidResponse("missing call_id".into()))?
                .to_owned();
            let name = item["name"].as_str().unwrap_or_default().to_owned();
            let arguments = item["arguments"].as_str().unwrap_or("{}").to_owned();
            if let Some(&idx) = calls.get(&call_id) {
                let prev: &ToolCallRequest = &tool_calls[idx];
                if prev.name != name || prev.arguments != arguments {
                    return Err(ProviderError::InvalidResponse(
                        "conflicting calls with the same call_id".into(),
                    ));
                }
                continue;
            }
            item["call_id"] = json!(call_id);
            calls.insert(call_id.clone(), tool_calls.len());
            tool_calls.push(ToolCallRequest {
                call_id,
                name,
                arguments,
            });
        } else if item_type == "message"
            && item.get("role").and_then(|r| r.as_str()) == Some("assistant")
        {
            if let Some(arr) = item.get("content").and_then(|c| c.as_array()) {
                for part in arr {
                    if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                        message_text.push_str(t);
                    }
                }
            }
        }
        new_items.push(item);
    }

    if !message_text.is_empty() {
        // A Responses gateway may send the entire answer in response.completed, without text deltas.
        if assistant_text.is_empty() {
            let _ = completed_tx.send(StreamDelta::Text(message_text.clone()));
        }
        assistant_text = message_text;
    } else if !assistant_text.is_empty() {
        new_items.push(json!({
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": assistant_text }]
        }));
    }

    Ok(ProviderTurnOutput {
        new_transcript_items: new_items,
        assistant_text,
        reasoning_text,
        tool_calls,
        context_input_tokens: usage.input_tokens,
        usage,
    })
}

pub(crate) async fn parse_openai_responses_sse_response(
    resp: reqwest::Response,
    idle: Duration,
    delta_tx: &mpsc::UnboundedSender<StreamDelta>,
    cancel: &CancellationToken,
) -> std::result::Result<ProviderTurnOutput, ProviderError> {
    let mut items_by_idx: BTreeMap<usize, Value> = BTreeMap::new();
    let mut assistant_text = String::new();
    let mut reasoning_text = String::new();
    let mut usage = TokenUsage::default();

    let mut sse = SseLineParser::default();
    let mut resp = resp;
    'stream: loop {
        let Some(events) = sse.read_events(&mut resp, idle, cancel).await? else {
            return Err(ProviderError::Transport(
                "stream ended before response.completed".into(),
            ));
        };
        for (event_name, data) in events {
            if data.trim() == "[DONE]" {
                return Err(ProviderError::Transport(
                    "stream ended before response.completed".into(),
                ));
            }
            let Ok(mut ev) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            if !ev["error"].is_null() {
                return Err(
                    classify_stream_error(&ev).with_retry_after(header_delay(resp.headers()))
                );
            }
            if matches!(ev["status"].as_str(), Some("completed" | "incomplete"))
                && ev["output"].is_array()
            {
                ev = json!({"type": "response.completed", "response": ev});
            }
            let ev_type = ev
                .get("type")
                .and_then(Value::as_str)
                .or(event_name.as_deref())
                .unwrap_or("");
            match ev_type {
                "response.function_call_arguments.delta" => {
                    timings::delta(ev["delta"].as_str().unwrap_or_default());
                }
                "response.output_text.delta" => {
                    if let Some(d) = ev.get("delta").and_then(|d| d.as_str()) {
                        timings::delta(d);
                        assistant_text.push_str(d);
                        let _ = delta_tx.send(StreamDelta::Text(d.to_string()));
                    }
                }
                "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                    if let Some(d) = ev.get("delta").and_then(|d| d.as_str()) {
                        timings::delta(d);
                        reasoning_text.push_str(d);
                        let _ = delta_tx.send(StreamDelta::Reasoning(d.to_string()));
                    }
                }
                "response.output_item.done" => {
                    let idx =
                        ev.get("output_index")
                            .and_then(|i| i.as_u64())
                            .unwrap_or(items_by_idx.len() as u64) as usize;
                    if let Some(item) = ev.get("item") {
                        items_by_idx.insert(idx, item.clone());
                    }
                    let _ = delta_tx.send(StreamDelta::BlockEnd);
                }
                "response.completed" | "response.incomplete" => {
                    check_response_end(ev_type, &ev["response"])?;
                    if let Some(resp_obj) = ev.get("response") {
                        if items_by_idx.is_empty() {
                            if let Some(arr) = resp_obj.get("output").and_then(|o| o.as_array()) {
                                for (i, it) in arr.iter().enumerate() {
                                    items_by_idx.insert(i, it.clone());
                                }
                            }
                        }
                    }
                    usage.add_response(&ev["response"]);
                    break 'stream;
                }
                "response.failed" | "error" => {
                    return Err(
                        classify_stream_error(&ev).with_retry_after(header_delay(resp.headers()))
                    )
                }
                _ => {}
            }
        }
    }

    finalize_openai_responses_items(
        items_by_idx.into_values().collect(),
        assistant_text,
        reasoning_text,
        usage,
        delta_tx,
    )
}

fn http_responses_url(api_base: &str) -> String {
    let base = api_base.trim_end_matches('/');
    let base = base.strip_suffix("/responses").unwrap_or(base);
    let base = if let Some(rest) = base.strip_prefix("wss://") {
        format!("https://{rest}")
    } else if let Some(rest) = base.strip_prefix("ws://") {
        format!("http://{rest}")
    } else {
        base.to_string()
    };
    format!("{base}/responses")
}

#[allow(clippy::too_many_arguments)]
async fn call_openai_responses(
    client: &reqwest::Client,
    cfg: &SessionConfig,
    cred: &ResolvedCredential,
    payload: &RequestBody,
    session_id: &str,
    delta_tx: &mpsc::UnboundedSender<StreamDelta>,
    cancel: &CancellationToken,
) -> std::result::Result<ProviderTurnOutput, ProviderError> {
    let url = http_responses_url(&cfg.api_base);

    let mut req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("Accept", "text/event-stream");
    if cfg.extra.get("prompt_cache_key") != Some(&Value::Bool(false)) {
        req = req.header("session_id", session_id);
    }
    if !cred.token.is_empty() {
        req = req.bearer_auth(&cred.token);
    }

    let resp = send_model_request(payload.http(req), cfg, cancel).await?;

    parse_openai_responses_sse_response(resp, stream_idle_timeout(cfg), delta_tx, cancel).await
}

pub(crate) fn build_openai_chat_payload(
    cfg: &SessionConfig,
    system_prompt: &str,
    wire_items: &[Value],
    tool_spec: &Value,
) -> RequestBody {
    let system = json!({ "role": "system", "content": system_prompt });
    let messages = std::iter::once(&system).chain(wire_items);
    let mut payload = json!({
        "model": cfg.model,
        "messages": null,
        "stream": true,
        "stream_options": { "include_usage": true },
    });
    if !tool_spec.is_null() {
        payload["tools"] = tool_definitions(tool_spec)
            .iter()
            .map(|tool_spec| {
                json!({
                    "type": "function",
                    "function": {
                        "name": tool_spec["name"],
                        "description": tool_spec["description"],
                        "parameters": tool_spec["parameters"],
                    }
                })
            })
            .collect();
    }
    effort::configure_chat(&mut payload, cfg);
    RequestBody::new(payload, "messages", messages)
}

#[derive(Default)]
struct ChatCall {
    index: Option<u64>,
    id: String,
    name: String,
    arguments: String,
    extra: serde_json::Map<String, Value>,
}

// Compatibility gateways may reuse index 0 for each call or omit it altogether.
// A fragment must belong to exactly one unfinished call. Never guess based on position.
fn chat_fragment<'a>(
    calls: &'a mut Vec<ChatCall>,
    tc: &Value,
) -> Result<&'a mut ChatCall, ProviderError> {
    let index = tc["index"]
        .as_u64()
        .or_else(|| tc["index"].as_str()?.parse().ok());
    let id = tc["id"].as_str().unwrap_or_default();
    let named = tc["function"]["name"]
        .as_str()
        .is_some_and(|s| !s.is_empty());
    let mut slot = calls.iter().position(|c| !id.is_empty() && c.id == id);
    if slot.is_none() {
        let mut candidates = calls.iter().enumerate().filter(|(_, c)| {
            (index.is_none() || c.index == index) && (id.is_empty() || (c.id.is_empty() && !named))
        });
        if let Some((pos, c)) = candidates.next() {
            if !named && candidates.clone().next().is_none() {
                slot = Some(pos);
            } else {
                for (n, candidate) in std::iter::once((pos, c)).chain(candidates) {
                    if serde_json::from_str::<serde::de::IgnoredAny>(&candidate.arguments).is_err()
                        && slot.replace(n).is_some()
                    {
                        return Err(ProviderError::InvalidResponse(
                            "ambiguous tool-call continuation".into(),
                        ));
                    }
                }
                if slot.is_none() && !named {
                    return Err(ProviderError::InvalidResponse(
                        "unmatched tool-call continuation".into(),
                    ));
                }
            }
        }
    }
    let pos = slot.unwrap_or_else(|| {
        calls.push(ChatCall {
            index,
            ..Default::default()
        });
        calls.len() - 1
    });
    let call = &mut calls[pos];
    if !id.is_empty() {
        call.id = id.to_owned();
    }
    Ok(call)
}

pub(crate) async fn parse_openai_chat_sse_response(
    resp: reqwest::Response,
    idle: Duration,
    delta_tx: &mpsc::UnboundedSender<StreamDelta>,
    cancel: &CancellationToken,
) -> std::result::Result<ProviderTurnOutput, ProviderError> {
    let mut assistant_text = String::new();
    let mut reasoning_text = String::new();
    let mut calls = Vec::new();
    let mut usage = TokenUsage::default();
    let mut sse = SseLineParser::default();
    let mut resp = resp;
    let mut finished = false;

    'stream: while let Some(events) = sse.read_events(&mut resp, idle, cancel).await? {
        for (_ev_name, data) in events {
            if data.trim() == "[DONE]" {
                finished = true;
                break 'stream;
            }
            let Ok(ev) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            if !ev["error"].is_null() {
                return Err(
                    classify_stream_error(&ev).with_retry_after(header_delay(resp.headers()))
                );
            }
            if let Some(u) = ev.get("usage") {
                usage.input_tokens = u
                    .get("prompt_tokens")
                    .or_else(|| u.get("input_tokens"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(usage.input_tokens);
                let cached = u
                    .get("prompt_tokens_details")
                    .and_then(|d| d.get("cached_tokens"))
                    .or_else(|| u.get("prompt_cache_hit_tokens"))
                    .and_then(|v| v.as_u64());
                if let Some(n) = cached {
                    timings::cache_reported(true);
                    usage.cached_tokens = n;
                }
                usage.output_tokens = u
                    .get("completion_tokens")
                    .or_else(|| u.get("output_tokens"))
                    .and_then(|v| v.as_u64())
                    .unwrap_or(usage.output_tokens);
                usage.chat_cost(u);
            }
            let Some(choice) = ev
                .get("choices")
                .and_then(|c| c.as_array())
                .and_then(|a| a.first())
            else {
                continue;
            };
            if matches!(
                choice["finish_reason"].as_str(),
                Some("length" | "content_filter")
            ) {
                return Err(ProviderError::InvalidResponse(
                    "truncated chat response".into(),
                ));
            }
            finished |= !choice["finish_reason"].is_null();
            let Some(delta) = choice.get("delta").or_else(|| choice.get("message")) else {
                continue;
            };
            if let Some(r) = delta
                .get("reasoning_content")
                .or_else(|| delta.get("reasoning"))
                .and_then(|v| v.as_str())
            {
                if !r.is_empty() {
                    if choice.get("delta").is_some() {
                        timings::delta(r);
                    }
                    reasoning_text.push_str(r);
                    let _ = delta_tx.send(StreamDelta::Reasoning(r.to_string()));
                }
            }
            if let Some(c) = delta.get("content").and_then(|v| v.as_str()) {
                if !c.is_empty() {
                    if choice.get("delta").is_some() {
                        timings::delta(c);
                    }
                    assistant_text.push_str(c);
                    let _ = delta_tx.send(StreamDelta::Text(c.to_string()));
                }
            }
            if let Some(tcs) = delta.get("tool_calls").and_then(|v| v.as_array()) {
                for tc in tcs {
                    let entry = chat_fragment(&mut calls, tc)?;
                    if let Some(fields) = tc.as_object() {
                        for (k, v) in fields {
                            if !matches!(k.as_str(), "index" | "id" | "function" | "type")
                                && !v.is_null()
                            {
                                entry.extra.insert(k.clone(), v.clone());
                            }
                        }
                    }
                    if let Some(f) = tc.get("function") {
                        if let Some(n) = f.get("name").and_then(|v| v.as_str()) {
                            entry.name.push_str(n);
                        }
                        if let Some(a) = f.get("arguments").and_then(|v| v.as_str()) {
                            if choice.get("delta").is_some() {
                                timings::delta(a);
                            }
                            entry.arguments.push_str(a);
                        }
                    }
                }
            }
        }
    }
    if !finished {
        return Err(ProviderError::Transport(
            "stream ended before the final chat chunk".into(),
        ));
    }
    let _ = delta_tx.send(StreamDelta::BlockEnd);

    let mut tool_calls = Vec::new();
    let mut wire_tool_calls = Vec::new();
    calls.sort_by_key(|c| c.index.unwrap_or(u64::MAX));
    for pc in calls {
        let call_id = if pc.id.is_empty() {
            format!("call_{}", uuid::Uuid::new_v4().simple())
        } else {
            pc.id
        };
        // An orphaned arguments delta is not authorization to invoke the shell.
        if pc.name.trim().is_empty() {
            return Err(ProviderError::InvalidResponse(
                "missing chat tool name".into(),
            ));
        }
        let name = pc.name;
        let args = if pc.arguments.is_empty() {
            "{}".into()
        } else {
            pc.arguments
        };
        let mut call = json!({
            "id": call_id,
            "type": "function",
            "function": {
                "name": name,
                "arguments": args,
            }
        });
        if let Some(fields) = call.as_object_mut() {
            fields.extend(pc.extra);
        }
        wire_tool_calls.push(call);
        tool_calls.push(ToolCallRequest {
            call_id,
            name,
            arguments: args,
        });
    }

    let mut msg = json!({
        "role": "assistant",
        "content": assistant_text,
    });
    if !reasoning_text.is_empty() {
        msg["reasoning_content"] = json!(reasoning_text);
    }
    if !wire_tool_calls.is_empty() {
        msg["tool_calls"] = json!(wire_tool_calls);
    }

    Ok(ProviderTurnOutput {
        new_transcript_items: vec![msg],
        assistant_text,
        reasoning_text,
        tool_calls,
        context_input_tokens: usage.input_tokens,
        usage,
    })
}

async fn send_openai_chat(
    client: &reqwest::Client,
    cfg: &SessionConfig,
    cred: &ResolvedCredential,
    payload: &RequestBody,
    session_id: &str,
    cancel: &CancellationToken,
) -> std::result::Result<reqwest::Response, ProviderError> {
    let url = format!("{}/chat/completions", cfg.api_base.trim_end_matches('/'));

    let mut req = client.post(&url).header("Content-Type", "application/json");
    if payload.frame.get("stream_options").is_some() {
        req = req.header("x-session-id", session_id);
    }
    if !cred.token.is_empty() {
        req = req.bearer_auth(&cred.token);
    }

    send_model_request(payload.http(req), cfg, cancel).await
}

pub(crate) fn build_anthropic_payload(
    cfg: &SessionConfig,
    system_prompt: &str,
    wire_items: &[Value],
    tool_spec: &Value,
) -> RequestBody {
    let messages = merge_anthropic_messages(wire_items);
    let max_tokens = cfg.max_output_tokens.unwrap_or(32_000);

    let mut payload = json!({
        "model": cfg.model,
        "max_tokens": max_tokens,
        "system": [{
            "type": "text",
            "text": system_prompt,
            "cache_control": { "type": "ephemeral" }
        }],
        "messages": null,
        "stream": true,
    });

    if !tool_spec.is_null() {
        payload["tools"] = tool_definitions(tool_spec)
            .iter()
            .map(|tool_spec| {
                json!({
                    "name": tool_spec["name"],
                    "description": tool_spec["description"],
                    "input_schema": tool_spec["parameters"],
                })
            })
            .collect();
    }

    let slug = cfg.model.to_ascii_lowercase().replace('.', "-");
    let adaptive = slug.contains("claude-")
        && !["claude-3", "-4-0", "-4-1", "-4-5"]
            .iter()
            .any(|p| slug.contains(p));
    let off = matches!(cfg.reasoning_effort.as_str(), "none" | "off" | "");
    if adaptive && off {
        payload["thinking"] = json!({"type":"disabled"});
    } else if adaptive {
        payload["thinking"] = json!({"type":"adaptive"});
        payload["output_config"] = json!({"effort":cfg.reasoning_effort});
    } else if !off
        && (cfg.model.contains("3-7") || cfg.model.contains("4") || cfg.model.contains("5"))
    {
        let budget = match cfg.reasoning_effort.as_str() {
            "low" => 2048,
            "medium" => 8192,
            _ => 16000,
        };
        if max_tokens > budget {
            payload["thinking"] = json!({
                "type": "enabled",
                "budget_tokens": budget
            });
        }
    }
    RequestBody::new(payload, "messages", messages)
}

struct AnthBlock {
    kind: String,
    text: String,
    thinking: String,
    signature: String,
    id: String,
    name: String,
    input_json: String,
}

#[derive(Default)]
pub(crate) struct AnthStreamAccumulator {
    finished: bool,
    blocks: BTreeMap<usize, AnthBlock>,
    assistant_text: String,
    reasoning_text: String,
    raw_in: u64,
    cache_read: u64,
    cache_create: u64,
    out_tok: u64,
}

impl AnthStreamAccumulator {
    pub(crate) fn feed_event(
        &mut self,
        ev: &Value,
        delta_tx: &mpsc::UnboundedSender<StreamDelta>,
    ) -> std::result::Result<(), ProviderError> {
        let ev_type = ev.get("type").and_then(|t| t.as_str()).unwrap_or("");
        match ev_type {
            "message_start" => {
                if let Some(u) = ev.get("message").and_then(|m| m.get("usage")) {
                    self.raw_in = u.get("input_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                    let cached = u.get("cache_read_input_tokens").and_then(|v| v.as_u64());
                    timings::cache_reported(cached.is_some());
                    self.cache_read = cached.unwrap_or(0);
                    self.cache_create = u
                        .get("cache_creation_input_tokens")
                        .and_then(|v| v.as_u64())
                        .unwrap_or(0);
                    self.out_tok = u.get("output_tokens").and_then(|v| v.as_u64()).unwrap_or(0);
                }
            }
            "content_block_start" => {
                let idx = ev.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                if let Some(cb) = ev.get("content_block") {
                    let kind = cb
                        .get("type")
                        .and_then(|t| t.as_str())
                        .unwrap_or("text")
                        .to_string();
                    self.blocks.insert(
                        idx,
                        AnthBlock {
                            kind,
                            text: cb
                                .get("text")
                                .and_then(|t| t.as_str())
                                .unwrap_or("")
                                .to_string(),
                            thinking: cb
                                .get("thinking")
                                .and_then(|t| t.as_str())
                                .unwrap_or("")
                                .to_string(),
                            signature: cb
                                .get("signature")
                                .and_then(|t| t.as_str())
                                .unwrap_or("")
                                .to_string(),
                            id: cb
                                .get("id")
                                .and_then(|t| t.as_str())
                                .unwrap_or("")
                                .to_string(),
                            name: cb
                                .get("name")
                                .and_then(|t| t.as_str())
                                .unwrap_or_default()
                                .to_string(),
                            input_json: String::new(),
                        },
                    );
                }
            }
            "content_block_delta" => {
                let idx = ev.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                if let (Some(blk), Some(d)) = (self.blocks.get_mut(&idx), ev.get("delta")) {
                    match d.get("type").and_then(|t| t.as_str()).unwrap_or("") {
                        "text_delta" => {
                            if let Some(t) = d.get("text").and_then(|v| v.as_str()) {
                                blk.text.push_str(t);
                                timings::delta(t);
                                self.assistant_text.push_str(t);
                                let _ = delta_tx.send(StreamDelta::Text(t.to_string()));
                            }
                        }
                        "thinking_delta" => {
                            if let Some(t) = d.get("thinking").and_then(|v| v.as_str()) {
                                blk.thinking.push_str(t);
                                timings::delta(t);
                                self.reasoning_text.push_str(t);
                                let _ = delta_tx.send(StreamDelta::Reasoning(t.to_string()));
                            }
                        }
                        "signature_delta" => {
                            if let Some(s) = d.get("signature").and_then(|v| v.as_str()) {
                                blk.signature.push_str(s);
                            }
                        }
                        "input_json_delta" => {
                            if let Some(p) = d.get("partial_json").and_then(|v| v.as_str()) {
                                timings::delta(p);
                                blk.input_json.push_str(p);
                            }
                        }
                        _ => {}
                    }
                }
            }
            "content_block_stop" => {
                let _ = delta_tx.send(StreamDelta::BlockEnd);
            }
            "message_stop" => self.finished = true,
            "message_delta" => {
                if matches!(
                    ev["delta"]["stop_reason"].as_str(),
                    Some("max_tokens" | "model_context_window_exceeded")
                ) {
                    return Err(classify_http_error(
                        400,
                        ev["delta"]["stop_reason"].to_string(),
                    ));
                }
                self.finished |= ev["delta"]["stop_reason"].is_string();
                if let Some(u) = ev.get("usage") {
                    if let Some(o) = u.get("output_tokens").and_then(|v| v.as_u64()) {
                        self.out_tok = o;
                    }
                }
            }
            "error" => {
                return Err(classify_stream_error(ev));
            }
            _ => {}
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> std::result::Result<ProviderTurnOutput, ProviderError> {
        if !self.finished {
            return Err(ProviderError::Transport(
                "stream ended before message_stop".into(),
            ));
        }
        let mut content_arr = Vec::new();
        let mut tool_calls = Vec::new();
        let mut call_ids = std::collections::HashSet::new();
        for blk in self.blocks.into_values() {
            match blk.kind.as_str() {
                "thinking" => {
                    content_arr.push(json!({
                        "type": "thinking",
                        "thinking": blk.thinking,
                        "signature": blk.signature,
                    }));
                }
                "tool_use" => {
                    if blk.name.trim().is_empty()
                        || blk.id.trim().is_empty()
                        || !call_ids.insert(blk.id.clone())
                    {
                        return Err(ProviderError::InvalidResponse(
                            "missing tool name or invalid tool_use ID".into(),
                        ));
                    }
                    let args_str = if blk.input_json.trim().is_empty() {
                        "{}".to_string()
                    } else {
                        blk.input_json
                    };
                    let parsed_input: Value =
                        serde_json::from_str(&args_str).unwrap_or_else(|_| json!({}));
                    content_arr.push(json!({
                        "type": "tool_use",
                        "id": blk.id,
                        "name": blk.name,
                        "input": parsed_input,
                    }));
                    tool_calls.push(ToolCallRequest {
                        call_id: blk.id,
                        name: blk.name,
                        arguments: args_str,
                    });
                }
                _ => {
                    if !blk.text.is_empty() {
                        content_arr.push(json!({
                            "type": "text",
                            "text": blk.text,
                        }));
                    }
                }
            }
        }

        let usage = TokenUsage {
            input_tokens: self.raw_in + self.cache_read + self.cache_create,
            cached_tokens: self.cache_read,
            cache_write_tokens: self.cache_create,
            output_tokens: self.out_tok,
            ..Default::default()
        };

        Ok(ProviderTurnOutput {
            new_transcript_items: vec![json!({
                "role": "assistant",
                "content": content_arr
            })],
            assistant_text: self.assistant_text,
            reasoning_text: self.reasoning_text,
            tool_calls,
            context_input_tokens: usage.input_tokens,
            usage,
        })
    }
}

pub(crate) async fn parse_anthropic_sse_response(
    resp: reqwest::Response,
    idle: Duration,
    delta_tx: &mpsc::UnboundedSender<StreamDelta>,
    cancel: &CancellationToken,
) -> std::result::Result<ProviderTurnOutput, ProviderError> {
    let mut acc = AnthStreamAccumulator::default();
    let mut sse = SseLineParser::default();
    let mut resp = resp;
    while let Some(events) = sse.read_events(&mut resp, idle, cancel).await? {
        for (_ev_name, data) in events {
            if data.is_empty() {
                continue;
            }
            let Ok(ev) = serde_json::from_str::<Value>(&data) else {
                continue;
            };
            acc.feed_event(&ev, delta_tx)
                .map_err(|e| e.with_retry_after(header_delay(resp.headers())))?;
            if ev["type"] == "message_stop" {
                return acc.finish();
            }
        }
    }

    acc.finish()
}

#[allow(clippy::too_many_arguments)]
async fn call_anthropic_messages(
    client: &reqwest::Client,
    cfg: &SessionConfig,
    cred: &ResolvedCredential,
    payload: &RequestBody,
    delta_tx: &mpsc::UnboundedSender<StreamDelta>,
    cancel: &CancellationToken,
) -> std::result::Result<ProviderTurnOutput, ProviderError> {
    let base = cfg.api_base.trim_end_matches('/');
    let url = if base.ends_with("/v1") {
        format!("{base}/messages")
    } else {
        format!("{base}/v1/messages")
    };

    let req = client
        .post(&url)
        .header("Content-Type", "application/json")
        .header("x-api-key", &cred.token)
        .header("anthropic-version", "2023-06-01");
    let resp = send_model_request(payload.http(req), cfg, cancel).await?;
    parse_anthropic_sse_response(resp, stream_idle_timeout(cfg), delta_tx, cancel).await
}

#[derive(Serialize)]
struct AnthropicMessage<'a> {
    content: Vec<std::borrow::Cow<'a, Value>>,
    role: &'a str,
}

/// Anthropic requires consecutive messages from the same role to be merged.
/// Borrow existing blocks; only the last block needs a private cache marker.
fn merge_anthropic_messages(items: &[Value]) -> Vec<AnthropicMessage<'_>> {
    use std::borrow::Cow;
    let mut merged: Vec<AnthropicMessage<'_>> = Vec::new();
    for item in items {
        let role = match item.get("role").and_then(Value::as_str) {
            None | Some("system") => "user",
            Some(role) => role,
        };
        let content = &item["content"];
        if !content.is_array() && !content.is_string() {
            continue;
        }
        if merged.last().is_none_or(|last| last.role != role) {
            merged.push(AnthropicMessage {
                content: Vec::new(),
                role,
            });
        }
        let blocks = &mut merged.last_mut().unwrap().content;
        if let Some(array) = content.as_array() {
            blocks.extend(array.iter().map(Cow::Borrowed));
        } else {
            blocks.push(Cow::Owned(json!({"type":"text", "text":content})));
        }
    }
    if let Some(block) = merged.last_mut().and_then(|msg| msg.content.last_mut()) {
        if block.is_object() {
            block.to_mut()["cache_control"] = json!({"type":"ephemeral"});
        }
    }
    merged
}

#[derive(Default)]
pub(crate) struct SseLineParser {
    buf: Vec<u8>,
    current_event: Option<String>,
    data_lines: Vec<String>,
    eof: bool,
}

impl SseLineParser {
    async fn read_events(
        &mut self,
        resp: &mut reqwest::Response,
        idle: Duration,
        cancel: &CancellationToken,
    ) -> std::result::Result<Option<Vec<(Option<String>, String)>>, ProviderError> {
        if self.eof {
            return Ok(None);
        }
        let json = resp
            .headers()
            .get("content-type")
            .and_then(|h| h.to_str().ok())
            .is_some_and(|s| s.starts_with("application/json"));
        // A proxy can keep the connection alive with comments long after the model has stalled.
        let timeout = tokio::time::sleep(idle * KEEPALIVE_GRACE);
        tokio::pin!(timeout);
        loop {
            let chunk = tokio::select! {
                biased;
                _ = cancel.cancelled() => return Err(ProviderError::Cancelled),
                _ = &mut timeout => return Err(ProviderError::idle_timeout()),
                c = resp.chunk() => c.map_err(ProviderError::from_http)?,
            };
            self.eof = chunk.is_none();
            if json {
                if let Some(chunk) = chunk {
                    self.buf.extend_from_slice(&chunk);
                    continue;
                }
                let data = String::from_utf8(std::mem::take(&mut self.buf))
                    .map_err(|e| ProviderError::Transport(e.to_string()))?;
                return Ok(Some(vec![(None, data)]));
            }
            let events = self.feed(chunk.as_deref().unwrap_or(b"\n\n"));
            if self.eof
                || events.iter().any(|(event, data)| {
                    event.as_deref() != Some("ping")
                        && !data.trim().is_empty()
                        && !is_ping(data.as_bytes())
                })
            {
                return Ok(Some(events));
            }
        }
    }

    pub(crate) fn feed(&mut self, chunk: &[u8]) -> Vec<(Option<String>, String)> {
        self.buf.extend_from_slice(chunk);
        let mut out = Vec::new();
        while let Some(pos) = self.buf.iter().position(|&b| b == b'\n') {
            let mut line_bytes: Vec<u8> = self.buf.drain(..=pos).collect();
            while matches!(line_bytes.last(), Some(b'\n' | b'\r')) {
                line_bytes.pop();
            }
            let line = String::from_utf8_lossy(&line_bytes);
            if line.is_empty() {
                if !self.data_lines.is_empty() {
                    let payload = self.data_lines.join("\n");
                    self.data_lines.clear();
                    out.push((self.current_event.take(), payload));
                } else {
                    self.current_event = None;
                }
            } else if line.starts_with(':') {
                // SSE comment / keepalive
            } else if let Some(ev) = line.strip_prefix("event:") {
                self.current_event = Some(ev.trim().to_string());
            } else if let Some(d) = line.strip_prefix("data:") {
                let trimmed = d.strip_prefix(' ').unwrap_or(d);
                self.data_lines.push(trimmed.to_string());
            }
        }
        out
    }
}

#[test]
fn chat_router_cost_never_counts_a_byok_fee_as_the_bill() {
    let mut usage = TokenUsage::default();
    for (byok, cost, expected) in [
        (true, json!(0.75), Some(1.0)),
        (false, json!(0.75), Some(0.25)),
        (true, Value::Null, None),
        (true, json!(-1), None),
        (true, json!(0), Some(0.25)),
    ] {
        usage.chat_cost(
            &json!({"cost":0.25,"is_byok":byok,"cost_details":{"upstream_inference_cost":cost}}),
        );
        assert_eq!(usage.direct_cost_usd, expected);
    }
    usage.chat_cost(&json!({"is_byok":true,"cost_details":{"upstream_inference_cost":0.8}}));
    assert_eq!(usage.direct_cost_usd, Some(0.8));
}

#[cfg(test)]
mod tests {
    use super::*;
    const IDLE: Duration = Duration::from_secs(5);
    use tokio_tungstenite::tungstenite::http::Response;

    fn response(content_type: &str, body: &str) -> reqwest::Response {
        Response::builder()
            .header("content-type", content_type)
            .body(body.to_owned())
            .unwrap()
            .into()
    }

    fn sse(body: &str) -> reqwest::Response {
        response("text/event-stream", body)
    }

    #[test]
    fn retry_delays_are_bounded_and_do_not_override_terminal_errors() {
        assert_eq!(retry_after("0.125"), Some(Duration::from_millis(125)));
        assert_eq!(
            retry_after("Wed, 21 Oct 2015 07:28:00 GMT"),
            Some(Duration::ZERO)
        );
        for raw in ["NaN", "-1", "inf", "not a date"] {
            assert_eq!(retry_after(raw), None);
        }
        let event = json!({"type":"error", "status":429, "headers":{"Retry-After":"3"},
            "error":{"retry_after_ms":1200}});
        assert!(
            matches!(classify_stream_error(&event), ProviderError::Http {
            retry_after: Some(delay), retryable: true, ..
        } if delay == Duration::from_secs(3))
        );
        for code in ["context_length_exceeded", "insufficient_quota"] {
            let frame =
                json!({"type":"error", "status":503, "error":{"code":code,"retry_after_ms":10}});
            assert!(matches!(
                classify_stream_error(&frame),
                ProviderError::Http {
                    retryable: false,
                    ..
                }
            ));
        }
    }

    #[tokio::test]
    async fn responses_call_identity_is_not_the_output_index() {
        let (tx, _) = mpsc::unbounded_channel();
        let call = json!({"type":"function_call","call_id":"a","name":"bash","arguments":"{}"});
        let mut other = call.clone();
        other["call_id"] = json!("b");
        let output = json!([call, call, other]);
        let body = json!({"type":"response.completed","response":{"output":output}});
        let out = parse_openai_responses_sse_response(
            sse(&format!("data: {body}\n\n")),
            IDLE,
            &tx,
            &CancellationToken::new(),
        )
        .await
        .unwrap();
        assert_eq!(out.tool_calls.len(), 2);
        assert_eq!(out.new_transcript_items, vec![call, other]);
    }

    #[tokio::test]
    async fn incomplete_terminal_discards_even_previously_done_calls() {
        let (tx, _) = mpsc::unbounded_channel();
        let call = json!({"type":"function_call","call_id":"a","name":"bash","arguments":"{}"});
        let done = json!({"type":"response.output_item.done","item":call});
        let terminal = json!({"status":"incomplete","output":[call],
            "incomplete_details":{"reason":"model_context_window_exceeded"}});
        let event = json!({"type":"response.incomplete","response":terminal});
        for resp in [
            sse(&format!("data: {done}\n\ndata: {event}\n\n")),
            response("application/json", &terminal.to_string()),
        ] {
            let err =
                parse_openai_responses_sse_response(resp, IDLE, &tx, &CancellationToken::new())
                    .await
                    .unwrap_err();
            assert!(crate::compaction::is_context_overflow_error(&err));
        }
    }

    #[test]
    fn context_errors_need_an_explicit_signal_not_a_transport_status() {
        use crate::compaction::is_context_overflow_error;
        assert!(!is_context_overflow_error(&classify_http_error(
            413,
            "body too large".into()
        )));
        for code in [413, 500, 503] {
            let err = classify_http_error(code, "context_length_exceeded".into());
            assert!(is_context_overflow_error(&err));
            assert!(matches!(
                err,
                ProviderError::Http {
                    retryable: false,
                    ..
                }
            ));
        }
    }

    async fn chat_tool_stream(calls: Vec<Value>) -> Result<ProviderTurnOutput, ProviderError> {
        let mut body = String::new();
        for call in calls {
            let chunk = json!({"choices":[{"delta":{"tool_calls":[call]}}]});
            body.push_str(&format!("data: {chunk}\n\n"));
        }
        body.push_str("data: [DONE]\n\n");
        parse_openai_chat_sse_response(
            sse(&body),
            IDLE,
            &mpsc::unbounded_channel().0,
            &CancellationToken::new(),
        )
        .await
    }

    #[tokio::test]
    async fn chat_reused_and_missing_indices_do_not_mix_arguments() {
        for idx in [json!(0), Value::Null] {
            let a = json!({"index":idx,"id":"a","function":{"name":"bash","arguments":"{"}});
            let b = json!({"index":idx,"id":"b","function":{"name":"bash","arguments":"{"}});
            let tail = json!({"index":idx,"function":{"arguments":"}"}});
            assert!(chat_tool_stream(vec![a.clone(), b.clone(), tail.clone()])
                .await
                .is_err());
            let out = chat_tool_stream(vec![
                a,
                b,
                json!({"id":"b","function":{"arguments":"\"x\":1}"}}),
                tail,
            ])
            .await
            .unwrap();
            assert_eq!(out.tool_calls.len(), 2);
            assert_eq!(out.tool_calls[0].arguments, "{}");
            assert_eq!(out.tool_calls[1].arguments, "{\"x\":1}");
        }
        let c = json!({"function":{"name":"bash","arguments":"{}"}});
        let out = chat_tool_stream(vec![c.clone(), c]).await.unwrap();
        assert_eq!(out.tool_calls.len(), 2);
        assert_ne!(out.tool_calls[0].call_id, out.tool_calls[1].call_id);
    }

    #[tokio::test]
    async fn unnamed_chat_calls_do_not_default_to_bash() {
        let tool = json!({"index":0,"id":"a","function":{"arguments":r#"{"command":"pwd"}"#}});
        assert!(matches!(
            chat_tool_stream(vec![tool]).await,
            Err(ProviderError::InvalidResponse(_))
        ));
    }

    #[tokio::test]
    async fn steered_cache_rate_requires_all_usage_reports() {
        timings::scoped(async {
            for (last, expected) in [
                (json!({}), None),
                (json!({"usage":{"input_tokens":2}}), None),
                (json!({"usage":{"input_tokens":2,"input_tokens_details":{"cached_tokens":3}}}), None),
                (json!({"usage":{"input_tokens":2,"input_tokens_details":{"cached_tokens":0}}}), Some(6)),
            ] {
                timings::begin(true);
                let mut usage = TokenUsage::default();
                usage.add_response(&json!({"usage":{"input_tokens":10,"input_tokens_details":{"cached_tokens":6}}}));
                let context = usage.add_response(&last);
                assert_eq!(usage.input_tokens, 10 + context);
                timings::finish(Some(&usage));
                assert_eq!(timings::take().requests[0].cached_tokens, expected);
            }
        }).await;
    }

    #[tokio::test]
    async fn anthropic_requires_an_explicit_tool_name_and_unique_ids() {
        let (tx, _) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let call = json!({"type":"tool_use", "id":"tool_1", "name":"bash"});
        for block in [
            json!({"type":"tool_use","id":"tool_2"}),
            json!({"type":"tool_use","name":"bash"}),
            call.clone(),
        ] {
            let mut body = String::new();
            for (index, item) in [call.clone(), block].into_iter().enumerate() {
                let event =
                    json!({"type":"content_block_start", "index":index,"content_block":item});
                body.push_str(&format!("data: {event}\n\n"));
            }
            body.push_str("data: {\"type\":\"message_stop\"}\n\n");
            assert!(matches!(
                parse_anthropic_sse_response(sse(&body), IDLE, &tx, &cancel).await,
                Err(ProviderError::InvalidResponse(_))
            ));
        }
        let valid = json!({"type":"content_block_start", "index":0,"content_block":call});
        let body = format!("data: {valid}\n\ndata: {{\"type\":\"message_stop\"}}\n\n");
        assert_eq!(
            parse_anthropic_sse_response(sse(&body), IDLE, &tx, &cancel)
                .await
                .unwrap()
                .tool_calls
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn unfinished_streams_never_return_partial_tool_calls() {
        let (tx, _) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let item =
            json!({"type": "function_call", "name": "bash", "call_id": "c1", "arguments": "{}"});
        let event = json!({"type": "response.output_item.done", "output_index": 0, "item": item});
        let body = format!("data: {event}\n\ndata: [DONE]\n\n");
        assert!(matches!(
            parse_openai_responses_sse_response(sse(&body), IDLE, &tx, &cancel).await,
            Err(ProviderError::Transport(_))
        ));
        let chat =
            json!({"choices": [{"delta": {"tool_calls": [{"id": "c1", "function": item}]}}]});
        let body = format!("data: {chat}\n\n");
        assert!(matches!(
            parse_openai_chat_sse_response(sse(&body), IDLE, &tx, &cancel).await,
            Err(ProviderError::Transport(_))
        ));
        let event = json!({"type": "content_block_start", "content_block": {"id": "c1", "type": "tool_use"}});
        let body = format!("data: {event}\n\n");
        assert!(matches!(
            parse_anthropic_sse_response(sse(&body), IDLE, &tx, &cancel).await,
            Err(ProviderError::Transport(_))
        ));
    }

    #[tokio::test]
    async fn terminal_event_at_eof_and_event_field_are_recognized() {
        let (tx, _) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let body = concat!(
            "event: response.output_text.delta\r\ndata: {\"delta\":\"ответ\"}\r\n\r\n",
            "event: response.completed\r\ndata: {\"response\":{\"usage\":{\"output_tokens\":5}}}"
        );
        let out = parse_openai_responses_sse_response(sse(body), IDLE, &tx, &cancel)
            .await
            .unwrap();
        assert_eq!(out.assistant_text, "ответ");
        assert_eq!(out.usage.output_tokens, 5);
        let body = "data: {\"type\":\"message_stop\"}";
        assert!(parse_anthropic_sse_response(sse(body), IDLE, &tx, &cancel)
            .await
            .is_ok());
    }

    #[tokio::test]
    async fn ws_missing_output_is_terminal_without_retry() {
        use futures_util::{SinkExt, StreamExt};
        let server = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let cfg = SessionConfig {
            api_base: format!("ws://{}/v1", server.local_addr().unwrap()),
            auth: "none".into(),
            ..Default::default()
        };
        let task = tokio::spawn(async move {
            let (socket, _) = server.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_async(socket).await.unwrap();
            let _create = socket.next().await.unwrap().unwrap();
            let frame = json!({"type":"error", "status":400, "error":{
                "code":"validation_error", "param":"input", "type":"invalid_request_error",
                "message":"No tool output found for function call call_test."}});
            socket
                .send(tokio_tungstenite::tungstenite::Message::text(
                    frame.to_string(),
                ))
                .await
                .unwrap();
        });
        let cred = crate::auth::resolve_credential(&cfg).await.unwrap();
        let (tx, _) = mpsc::unbounded_channel();
        let error = call_provider_with_retries(
            &cfg,
            &cred,
            "",
            &[],
            &Value::Null,
            "session",
            tx,
            |_, _, _, _| panic!("a malformed request must not be retried"),
            CancellationToken::new(),
        )
        .await
        .unwrap_err();
        task.await.unwrap();
        assert!(matches!(
            error,
            ProviderError::TranscriptRejected { status: 400, .. }
        ));
    }

    #[tokio::test]
    async fn responses_stream_errors_use_status_then_provider_code() {
        let (tx, _) = mpsc::unbounded_channel();
        for (frame, expected, retry) in [
            (
                json!({"type":"error","status":"429", "error":{"type":"invalid_request_error"}}),
                429,
                true,
            ),
            (
                json!({"type":"response.failed","response":{"error":{"status_code":503}}}),
                503,
                true,
            ),
            (
                json!({"type":"response.failed","response":{"error":{"code":"rate_limit_exceeded"}}}),
                429,
                true,
            ),
            (
                json!({"type":"error","error":{"code":"insufficient_quota"}}),
                429,
                false,
            ),
            (
                json!({"type":"error","error":{"code":"validation_error","param":"model"}}),
                400,
                false,
            ),
            (
                json!({"type":"error","error":{"type":"authentication_error"}}),
                401,
                false,
            ),
            (json!({"type":"error","status":500}), 500, true),
        ] {
            let response = sse(&format!("data: {frame}\n\n"));
            let error =
                parse_openai_responses_sse_response(response, IDLE, &tx, &CancellationToken::new())
                    .await
                    .unwrap_err();
            assert!(
                matches!(error,ProviderError::Http{status,retryable,..} if status==expected && retryable==retry),
                "{error}"
            );
        }
        for message in [
            "No tool output found for function call",
            "No tool call found for function call output",
        ] {
            let frame = json!({"type":"response.failed","response":{"error":{"message":message}}});
            assert!(matches!(
                classify_stream_error(&frame),
                ProviderError::TranscriptRejected { status: 400, .. }
            ));
        }
    }

    #[tokio::test]
    async fn responses_emit_completed_text_exactly_once_with_or_without_deltas() {
        let message = json!({"type":"message","role":"assistant","content":[{"type":"output_text","text":"done"}]});
        let done = json!({"type":"response.completed","response":{"output":[message]}});
        let delta = json!({"type":"response.output_text.delta","delta":"done"});
        for prefix in [String::new(), format!("data: {delta}\n\n")] {
            let (tx, mut rx) = mpsc::unbounded_channel();
            parse_openai_responses_sse_response(
                sse(&format!("{prefix}data: {done}\n\n")),
                IDLE,
                &tx,
                &CancellationToken::new(),
            )
            .await
            .unwrap();
            assert!(matches!(rx.try_recv(), Ok(StreamDelta::Text(text)) if text == "done"));
            assert!(rx.try_recv().is_err());
        }
    }

    #[test]
    fn only_a_structured_invalid_prompt_code_stops_the_turn() {
        let error =
            json!({"code":"invalid_prompt", "type":"invalid_request_error", "param":"input"});
        let nested = json!({"type":"response.failed", "response":{"error":error}});
        assert!(matches!(
            classify_stream_error(&nested),
            ProviderError::InvalidPrompt { status: 400, .. }
        ));
        let wrapped = classify_http_error(500, nested.to_string());
        assert!(matches!(
            wrapped,
            ProviderError::InvalidPrompt { status: 500, .. }
        ));
        let unrelated =
            json!({"error":{"code":"server_error", "message":"unrelated invalid_prompt text"}});
        assert!(matches!(
            classify_http_error(503, unrelated.to_string()),
            ProviderError::Http {
                retryable: true,
                ..
            }
        ));
    }

    #[test]
    fn http_rejection_is_specific_to_history_not_other_bad_requests() {
        for status in [400, 422] {
            assert!(matches!(
                classify_http_error(status, "invalid input[3]".into()),
                ProviderError::TranscriptRejected { .. }
            ));
            assert!(matches!(
                classify_http_error(status, "invalid temperature".into()),
                ProviderError::Http {
                    retryable: false,
                    ..
                }
            ));
        }
        let overflow = classify_http_error(
            400,
            json!({"error":{"code":"context_length_exceeded",
            "param":"input"}})
            .to_string(),
        );
        assert!(matches!(
            overflow,
            ProviderError::Http {
                retryable: false,
                ..
            }
        ));
        assert!(crate::compaction::is_context_overflow_error(&overflow));
    }

    #[tokio::test]
    async fn chat_errors_inside_successful_http_responses_are_propagated() {
        let (tx, _) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let body = "data: {\"error\":{\"code\":429}}\n\ndata: [DONE]\n\n";
        assert!(matches!(
            parse_openai_chat_sse_response(sse(body), IDLE, &tx, &cancel).await,
            Err(ProviderError::Http {
                status: 429,
                retryable: true,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn non_streamed_compatible_endpoints_keep_complete_answers_and_vendor_tool_fields() {
        let (tx, _) = mpsc::unbounded_channel();
        let cancel = CancellationToken::new();
        let calls = json!([{
            "id": "c1", "function": {"name": "bash", "arguments": "{}"},
            "extra_content": {"google": {"thought_signature": "example"}}
        }]);
        let body =
            json!({"choices": [{"message": {"tool_calls": calls}, "finish_reason": "tool_calls"}]});
        let resp = response("application/json; charset=utf-8", &body.to_string());
        let out = parse_openai_chat_sse_response(resp, IDLE, &tx, &cancel)
            .await
            .unwrap();
        assert_eq!(out.tool_calls.len(), 1);
        assert_eq!(
            out.new_transcript_items[0]["tool_calls"][0]["extra_content"],
            calls[0]["extra_content"]
        );

        let body = json!({"status": "completed", "output": [
            {"type": "message", "role": "assistant", "content": [{"text": "один "}]},
            {"type": "message", "role": "assistant", "content": [{"text": "два"}]}
        ]});
        let resp = response("application/json", &body.to_string());
        let out = parse_openai_responses_sse_response(resp, IDLE, &tx, &cancel)
            .await
            .unwrap();
        assert_eq!(out.assistant_text, "один два");
    }

    #[test]
    fn fallback_url_works_for_later_turns_and_existing_response_suffix() {
        assert_eq!(
            http_responses_url("wss://example.test/v1/responses/"),
            "https://example.test/v1/responses"
        );
        assert_eq!(
            http_responses_url("ws://localhost:9000"),
            "http://localhost:9000/responses"
        );
    }

    #[test]
    fn astra_prefix_is_wire_only_and_cache_affinity_is_session_scoped() {
        let mut cfg = SessionConfig {
            model: "gpt-6.3-astra".into(),
            ..Default::default()
        };
        let cred = ResolvedCredential {
            token: String::new(),
            source: crate::auth::CredentialSource::LocalUnauthenticated,
            is_chatgpt_plan: true,
        };
        let history = [json!({"role":"user","content":"original"})];
        let encode = |cfg: &SessionConfig, id: &str, tools: bool| -> Value {
            let spec = if tools {
                json!({"name":"bash"})
            } else {
                Value::Null
            };
            let mut body = build_request(
                resolve_provider_route(cfg),
                cfg,
                &cred,
                "exact prompt",
                &history,
                &spec,
            );
            set_cache_key(&mut body, cfg, id);
            crate::ws_responses::set_create_frame(&mut body);
            serde_json::from_slice(&body.contiguous()).unwrap()
        };
        let first = encode(&cfg, "session-a", true);
        assert_eq!(first["instructions"], "");
        assert_eq!(first["input"][0]["role"], "developer");
        assert_eq!(first["input"][0]["content"][0]["text"], "exact prompt");
        assert_eq!(first["input"][1], history[0]);
        assert_eq!(first["prompt_cache_key"], "session-a");
        assert_eq!(
            encode(&cfg, "session-b", false)["instructions"],
            "exact prompt"
        );
        cfg.reasoning_effort = "persistent".into();
        assert_eq!(
            encode(&cfg, "session-b", true)["instructions"],
            "exact prompt"
        );
        cfg.reasoning_effort = "high".into();
        cfg.extra.insert("prompt_cache_key".into(), json!(false));
        assert_eq!(encode(&cfg, "id", true)["instructions"], "exact prompt");
        assert!(encode(&cfg, "id", true).get("prompt_cache_key").is_none());
        cfg.extra.clear();
        cfg.provider = "openai-chat".into();
        assert_eq!(
            encode(&cfg, "session-b", true)["prompt_cache_key"],
            "session-b"
        );
        cfg.provider = "openai-responses".into();
        cfg.api_base = "https://gateway.invalid/v1".into();
        let custom = encode(&cfg, "id", true);
        assert!(custom.get("prompt_cache_key").is_none());
        assert_eq!(custom["instructions"], "exact prompt");
        assert_eq!(custom["input"], json!(history));
    }

    #[test]
    fn trace_replays_provider_specific_envelopes_and_does_not_change_input() {
        let dir = tempfile::tempdir().unwrap();
        let mut trace = CallTrace::open_at(dir.path()).unwrap();
        let mut cfg = SessionConfig {
            model: "auto".into(),
            max_output_tokens: Some(4096),
            ..Default::default()
        };
        let cred = ResolvedCredential {
            token: String::new(),
            source: crate::auth::CredentialSource::LocalUnauthenticated,
            is_chatgpt_plan: false,
        };
        let input = vec![
            json!({"role":"system", "content":"<items>"}),
            json!({"role":"user", "status":"ok", "id":"server", "content":[{"id":"nested", "text":"строка\n\""}]}),
            json!({"type":"reasoning", "summary":[]}),
            json!({"type":"reasoning", "encrypted_content":"example", "id":"omit"}),
        ];
        let original = input.clone();
        let spec = json!({"name":"bash","description":"local test","parameters":{"type":"object"}});
        let mut encoded = vec![];
        for route in [
            ResolvedRoute::OpenAiResponses,
            ResolvedRoute::OpenAiChat,
            ResolvedRoute::Copilot,
            ResolvedRoute::Anthropic,
            ResolvedRoute::VertexClaude,
            ResolvedRoute::BedrockAnthropic,
            ResolvedRoute::BedrockOpenAi,
            ResolvedRoute::AzureClaude,
            ResolvedRoute::VertexGemini,
            ResolvedRoute::AzureOpenAi,
            ResolvedRoute::AzureOpenAi,
        ] {
            let body = build_request(route, &cfg, &cred, "<items>", &input, &spec);
            let bytes = body.contiguous();
            let value: Value = serde_json::from_slice(&bytes).unwrap();
            match route {
                ResolvedRoute::Anthropic
                | ResolvedRoute::VertexClaude
                | ResolvedRoute::BedrockAnthropic
                | ResolvedRoute::AzureClaude => {
                    assert_eq!(
                        value["messages"],
                        json!([{"role":"user", "content":[
                        {"type":"text", "text":"<items>"},
                        {"id":"nested", "text":"строка\n\"", "cache_control":{"type":"ephemeral"}}]}])
                    );
                    assert_eq!(value["tools"][0]["input_schema"], spec["parameters"]);
                    if route == ResolvedRoute::BedrockAnthropic {
                        assert!(value.get("model").is_none() && value.get("stream").is_none());
                        assert_eq!(value["anthropic_version"], "bedrock-2023-05-31");
                    } else if route == ResolvedRoute::VertexClaude {
                        assert!(value.get("model").is_none());
                        assert_eq!(value["anthropic_version"], "vertex-2023-10-16");
                        assert_eq!(value["stream"], true);
                    }
                }
                _ if route == ResolvedRoute::OpenAiResponses
                    || (route == ResolvedRoute::AzureOpenAi
                        && !cfg.extra.contains_key("azure_mode")) =>
                {
                    assert_eq!(
                        value["input"],
                        json!([input[0], {"role":"user", "content":input[1]["content"]},
                        {"type":"reasoning", "encrypted_content":"example"}])
                    );
                    assert_eq!(value["max_output_tokens"], 4096);
                    assert_eq!(value["tools"][0], spec);
                }
                _ => {
                    assert_eq!(
                        value["messages"][0],
                        json!({"role":"system","content":"<items>"})
                    );
                    assert_eq!(&value["messages"].as_array().unwrap()[1..], &input);
                    assert_eq!(
                        value["model"],
                        if route == ResolvedRoute::Copilot {
                            "gpt-4.1"
                        } else {
                            "auto"
                        }
                    );
                }
            }
            trace.record_encoded(&body, 1).unwrap();
            encoded.push(bytes);
            if route == ResolvedRoute::AzureOpenAi {
                cfg.extra.insert("azure_mode".into(), json!("chat"));
            }
        }
        assert_eq!(input, original);
        let reader = crate::calltrace::TraceReader::open_at(dir.path()).unwrap();
        for (i, bytes) in encoded.iter().enumerate() {
            assert_eq!(
                serde_json::to_vec(&reader.rebuild_request_body(i + 1).unwrap()).unwrap(),
                *bytes
            );
            assert!(reader.check_request_hash(i + 1).unwrap());
        }
    }
}
