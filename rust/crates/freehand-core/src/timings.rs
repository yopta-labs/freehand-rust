//! Local, monotonic measurements. No prompts, endpoints, headers or tool arguments go into this record.
use crate::providers::TokenUsage;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::future::Future;
use std::time::Instant;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct TurnTimings {
    pub requests: Vec<RequestTiming>,
    pub tools: usize,
    pub tools_us: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct RequestTiming {
    pub ws: bool,
    pub compaction: bool,
    pub ok: bool,
    pub prepare_us: u64,
    /// From dispatch until the response ends. Both headers and TTFT are offsets inside this interval.
    pub provider_us: u64,
    pub headers_us: Option<u64>,
    pub ttft_us: Option<u64>,
    pub input_tokens: u64,
    pub cached_tokens: Option<u64>,
    pub output_tokens: u64,
}

// All transports, including the cloud adapters, poll their parsers in the calling task. Scope the
// clock to one turn, not an OS thread or a shared client. Background jobs don't inherit it.
tokio::task_local! {
    static CLOCK: RefCell<Clock>;
}

#[derive(Default)]
struct Clock {
    turn: TurnTimings,
    preparing: Option<Instant>,
    compaction: bool,
    attempt: Option<Attempt>,
}

struct Attempt {
    ws: bool,
    starting: Instant,
    dispatched: Option<Instant>,
    cache_reported: Option<bool>,
    headers_us: Option<u64>,
    ttft_us: Option<u64>,
}

pub(crate) async fn scoped<T>(turn: impl Future<Output = T>) -> T {
    CLOCK.scope(RefCell::default(), turn).await
}

pub(crate) fn take() -> TurnTimings {
    CLOCK.with(|c| std::mem::take(&mut c.borrow_mut().turn))
}

pub(crate) fn tool_done(start: Instant) {
    CLOCK.with(|c| {
        let mut clock = c.borrow_mut();
        clock.turn.tools += 1;
        clock.turn.tools_us += start.elapsed().as_micros() as u64;
    });
}

pub(crate) fn preparing(compaction: bool) {
    let _ = CLOCK.try_with(|c| {
        let mut clock = c.borrow_mut();
        clock.preparing = Some(Instant::now());
        clock.compaction = compaction;
    });
}

pub(crate) fn begin(ws: bool) {
    let _ = CLOCK.try_with(|c| {
        let mut clock = c.borrow_mut();
        // A retry starts after backoff, not at the beginning of the original request.
        clock.attempt = Some(Attempt {
            ws,
            starting: clock.preparing.take().unwrap_or_else(Instant::now),
            dispatched: None,
            cache_reported: None,
            headers_us: None,
            ttft_us: None,
        });
    });
}

pub(crate) fn dispatch() {
    let _ = CLOCK.try_with(|c| {
        if let Some(req) = &mut c.borrow_mut().attempt {
            req.dispatched = Some(Instant::now());
        }
    });
}

pub(crate) fn headers() {
    let _ = CLOCK.try_with(|c| {
        if let Some(req) = &mut c.borrow_mut().attempt {
            req.headers_us = req.dispatched.map(|t| t.elapsed().as_micros() as u64);
        }
    });
}

// Only real incremental text, reasoning or tool argument data qualifies. Final JSON, heartbeat,
// role, empty delta and response.created frames are not observations of the first token.
pub(crate) fn delta(text: &str) {
    if !text.is_empty() {
        let _ = CLOCK.try_with(|c| {
            if let Some(req) = &mut c.borrow_mut().attempt {
                if req.ttft_us.is_none() {
                    req.ttft_us = req.dispatched.map(|t| t.elapsed().as_micros() as u64);
                }
            }
        });
    }
}

// A missing cache counter is not a measured zero. A steered WS request may have multiple
// usage reports; a partial numerator must not be divided by the combined input token count.
pub(crate) fn cache_reported(reported: bool) {
    let _ = CLOCK.try_with(|c| {
        if let Some(req) = &mut c.borrow_mut().attempt {
            req.cache_reported = Some(reported && req.cache_reported.unwrap_or(true));
        }
    });
}

pub(crate) fn finish(usage: Option<&TokenUsage>) {
    let _ = CLOCK.try_with(|c| {
        let mut clock = c.borrow_mut();
        let Some(req) = clock.attempt.take() else {
            return;
        };
        let end = Instant::now();
        let dispatched = req.dispatched.unwrap_or(end);
        let compaction = clock.compaction;
        clock.turn.requests.push(RequestTiming {
            ws: req.ws,
            compaction,
            ok: usage.is_some(),
            prepare_us: dispatched.duration_since(req.starting).as_micros() as u64,
            provider_us: end.duration_since(dispatched).as_micros() as u64,
            headers_us: req.headers_us,
            ttft_us: req.ttft_us,
            input_tokens: usage.map_or(0, |u| u.input_tokens),
            cached_tokens: usage
                .filter(|u| req.cache_reported == Some(true) && u.cached_tokens <= u.input_tokens)
                .map(|u| u.cached_tokens),
            output_tokens: usage.map_or(0, |u| u.output_tokens),
        });
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn interleaved_calls_have_independent_clocks_and_missing_samples_stay_unknown() {
        let turn = |flag| {
            scoped(async move {
                preparing(flag);
                begin(false);
                dispatch();
                headers();
                delta("");
                tokio::task::yield_now().await;
                if flag {
                    delta("token");
                }
                cache_reported(true);
                if flag {
                    cache_reported(false);
                    cache_reported(true);
                }
                finish(Some(&TokenUsage {
                    input_tokens: 10,
                    ..Default::default()
                }));
                take().requests.pop().unwrap()
            })
        };
        let (a, b) = tokio::join!(turn(true), turn(false));
        assert!(a.compaction && a.ttft_us.is_some() && a.cached_tokens.is_none());
        assert!(!b.compaction && b.ttft_us.is_none() && b.cached_tokens == Some(0));
    }
}
