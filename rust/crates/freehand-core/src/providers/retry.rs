use super::{Duration, ProviderError, SessionConfig, Value};

#[derive(Default)]
pub(super) struct Retries {
    requests: u32,
    streams: u32,
    offline: u32,
    waited: Duration,
}

impl Retries {
    pub fn next(&mut self, cfg: &SessionConfig, err: &ProviderError) -> Option<(u32, Duration)> {
        let number = |name, default| {
            cfg.extra
                .get(name)
                .and_then(Value::as_u64)
                .unwrap_or(default)
        };
        let budget = cfg
            .extra
            .get("retry_budget_s")
            .and_then(Value::as_f64)
            .unwrap_or(f64::INFINITY);
        if self.waited.as_secs_f64() >= budget {
            return None;
        }
        let stream = matches!(
            err,
            ProviderError::Transport(_) | ProviderError::Http { stream: true, .. }
        );
        let (attempts, limit) = if stream {
            (&mut self.streams, number("stream_max_retries", 5))
        } else {
            (&mut self.requests, number("request_max_retries", 4))
        };
        let connecting = matches!(err, ProviderError::Connection(_));
        let local = connecting && crate::auth::local_endpoint(&cfg.api_base);
        if limit == 0 || (local && *attempts >= 2) {
            return None;
        }
        let wait = if u64::from(*attempts) >= limit {
            // Never indefinitely retry an HTTP status, certificate error or partial reply.
            if !connecting
                || local
                || cfg.extra.get("unbounded_connection_retries") == Some(&Value::Bool(false))
            {
                return None;
            }
            let delay = (5u64 << self.offline.min(4)).min(60);
            self.offline = self.offline.saturating_add(1);
            Duration::from_secs(delay)
        } else {
            let delay = match err {
                ProviderError::Http {
                    retry_after: Some(delay),
                    ..
                } if delay.as_secs_f64() > 300. => return None,
                ProviderError::Http {
                    retry_after: Some(delay),
                    ..
                } => *delay,
                _ => {
                    let jitter = 0.9 + rand::random::<f64>() * 0.2;
                    Duration::from_secs_f64(
                        (0.2 * (1u32 << (*attempts).min(7)) as f64).min(15.) * jitter,
                    )
                }
            };
            *attempts = attempts.saturating_add(1);
            delay
        };
        self.waited = self.waited.saturating_add(wait);
        if self.waited.as_secs_f64() > budget {
            return None;
        }
        Some((
            self.requests
                .saturating_add(self.streams)
                .saturating_add(self.offline),
            wait,
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn retry_limits_are_independent_but_share_a_fractional_budget() {
        let mut cfg = SessionConfig::default();
        let mut retries = Retries::default();
        cfg.extra.insert("request_max_retries".into(), json!(1));
        cfg.extra.insert("stream_max_retries".into(), json!(3));
        cfg.extra.insert("retry_budget_s".into(), json!(0.75));
        let error = |stream| ProviderError::Http {
            status: 503,
            body: String::new(),
            retryable: true,
            retry_after: Some(Duration::from_millis(250)),
            stream,
        };
        assert_eq!(retries.next(&cfg, &error(false)).unwrap().0, 1);
        assert!(retries.next(&cfg, &error(false)).is_none());
        assert_eq!(retries.next(&cfg, &error(true)).unwrap().0, 2);
        assert_eq!(retries.next(&cfg, &error(true)).unwrap().0, 3);
        assert!(retries.next(&cfg, &error(true)).is_none());
        cfg.extra.insert("retry_budget_s".into(), json!(0));
        assert!(Retries::default().next(&cfg, &error(false)).is_none());
    }

    #[test]
    fn only_remote_connection_failures_can_wait_for_the_network() {
        let mut cfg = SessionConfig::default();
        let mut retries = Retries::default();
        let err = ProviderError::Connection(String::new());
        for _ in 0..4 {
            assert!(retries.next(&cfg, &err).is_some());
        }
        for secs in [5, 10, 20, 40, 60, 60] {
            assert_eq!(
                retries.next(&cfg, &err).unwrap().1,
                Duration::from_secs(secs)
            );
        }
        assert!(retries
            .next(&cfg, &ProviderError::Request(String::new()))
            .is_none());
        cfg.extra
            .insert("unbounded_connection_retries".into(), json!(false));
        assert!(retries.next(&cfg, &err).is_none());
        cfg.extra.clear();
        cfg.api_base = "http://[::1]:4000".into();
        let mut local = Retries::default();
        for _ in 0..2 {
            assert!(local.next(&cfg, &err).is_some());
        }
        assert!(local.next(&cfg, &err).is_none());
    }
}
