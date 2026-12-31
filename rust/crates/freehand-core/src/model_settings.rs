//! Freeze connection defaults once. Model switches must not inherit the previous model's overrides.
use crate::config::{lookup_model_metadata, SessionConfig};
use crate::session::SessionHandle;
use anyhow::{ensure, Context, Result};
use serde_json::{Map, Value};

const MODEL_KEYS: &[&str] = &[
    "context_window",
    "max_output_tokens",
    "reasoning_effort",
    "image_max_bytes",
    "service_tier",
    "request_extra",
];

fn validate_options(settings: &Map<String, Value>) -> Result<()> {
    for (key, value) in settings.iter().filter(|(_, v)| !v.is_null()) {
        let valid = match key.as_str() {
            "context_window" | "max_output_tokens" | "image_max_bytes" => {
                value.as_u64().is_some_and(|n| n > 0)
            }
            "reasoning_effort" | "service_tier" => {
                value.as_str().is_some_and(|s| !s.trim().is_empty())
            }
            "request_extra" => value.as_object().is_some_and(|obj| {
                !["model", "messages", "input", "stream", "tools"]
                    .iter()
                    .any(|key| obj.contains_key(*key))
            }),
            _ => continue,
        };
        ensure!(valid, "Invalid model setting: {key}");
    }
    Ok(())
}

fn gateway_provider<'a>(name: &str, gw: &'a Value) -> Result<&'a str> {
    if let Some(value) = gw.get("model_providers") {
        let rules = value
            .as_object()
            .context("gateway.model_providers must be an object")?;
        let mut best = None;
        for (id, provider) in rules {
            let prefix = id.strip_suffix('*');
            ensure!(
                !id.is_empty() && id.trim() == id && id.chars().count() <= 1000
                    && !prefix.unwrap_or(id).contains('*')
                    && matches!(provider.as_str(), Some("openai-responses" | "openai-chat" | "anthropic")),
                "gateway.model_providers: expected model ID or prefix* and openai-responses, openai-chat or anthropic"
            );
            if prefix.is_some_and(|p| name.starts_with(p))
                && best.is_none_or(|(len, _)| id.len() > len)
            {
                best = Some((id.len(), provider));
            }
        }
        if let Some(value) = rules.get(name).or_else(|| best.map(|(_, v)| v)) {
            return Ok(value.as_str().unwrap());
        }
    }
    // Deployment namespaces and account names are not model families. Keep the two legacy substring routes.
    static CHAT: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(concat!(r"(?:^|[-._])(?:deepseek|kimi|moonshot|qwen|qwq|glm|chatglm|minimax|grok|",
            r"gpt-oss|llama|gemma|phi|mistral|mixtral|codestral|devstral|ministral|pixtral)(?:$|[-._:0-9])")).unwrap()
    });
    let lower = name.to_ascii_lowercase();
    let slug = lower.split('@').next().unwrap().rsplit('/').next().unwrap();
    Ok(if lower.contains("claude-") {
        "anthropic"
    } else if lower.contains("gemini-") || CHAT.is_match(slug) {
        "openai-chat"
    } else {
        "openai-responses"
    })
}

pub fn validate_model_settings(profile: &Map<String, Value>) -> Result<()> {
    validate_options(profile)?;
    if let Some(options) = profile.get("model_options").filter(|v| !v.is_null()) {
        for entry in options
            .as_object()
            .context("Invalid model_options")?
            .values()
        {
            validate_options(entry.as_object().context("Invalid model override")?)?;
        }
    }
    if let Some(gw) = profile.get("gateway").filter(|g| !g.is_null()) {
        ensure!(
            !matches!(
                profile.get("auth").and_then(Value::as_str),
                Some("chatgpt" | "google")
            ),
            "A gateway needs its own authentication settings"
        );
        for key in ["api_base", "anthropic_api_base"] {
            if key != "api_base" && gw[key].is_null() {
                continue;
            }
            let raw = gw[key].as_str().context("Invalid gateway endpoint")?;
            let url = url::Url::parse(raw).context("Invalid gateway endpoint")?;
            ensure!(
                url.host().is_some()
                    && url.username().is_empty()
                    && url.password().is_none()
                    && url.query().is_none()
                    && url.fragment().is_none()
                    && (url.scheme() == "https"
                        || url.scheme() == "http" && crate::auth::local_endpoint(raw)),
                "Gateway requires HTTPS or loopback HTTP"
            );
        }
        gateway_provider("", gw)?;
        if !gw["accounts"].is_null() {
            for (prefix, account) in gw["accounts"]
                .as_object()
                .context("Invalid gateway accounts")?
            {
                ensure!(
                    !prefix.trim_end_matches('-').is_empty()
                        && account.as_str().is_some_and(|v| !v.is_empty()),
                    "Invalid gateway account mapping"
                );
            }
        }
    }
    Ok(())
}

impl SessionConfig {
    pub fn initialize_model(&mut self, profile: &Map<String, Value>) -> Result<()> {
        validate_model_settings(profile)?;
        let defaults: Map<_, _> = MODEL_KEYS
            .iter()
            .filter_map(|&key| {
                let value = profile
                    .get("model_defaults")
                    .and_then(|d| d.get(key))
                    .or_else(|| profile.get(key))?;
                Some((key.to_owned(), value.clone()))
            })
            .collect();
        self.extra
            .insert("model_defaults".into(), Value::Object(defaults));
        self.select_model(&self.model.clone())
    }

    pub fn select_model(&mut self, name: &str) -> Result<()> {
        ensure!(!name.trim().is_empty(), "Missing model name");
        let options = self.extra.get("model_options").and_then(Value::as_object);
        let overrides = options.and_then(|m| m.get(name));
        let defaults = self.extra.get("model_defaults");
        let field = |key: &str| {
            overrides
                .and_then(|m| m.get(key))
                .filter(|v| !v.is_null())
                .or_else(|| defaults.and_then(|m| m.get(key)))
                .filter(|v| !v.is_null())
        };
        let metadata = lookup_model_metadata(self.catalog_name(name));
        self.context_window = field("context_window")
            .and_then(Value::as_u64)
            .or(metadata.context_window)
            .or(Some(272_000));
        self.max_output_tokens = field("max_output_tokens")
            .and_then(Value::as_u64)
            .or(metadata.max_output_tokens);
        if options.is_some_and(|m| !m.is_empty()) {
            self.reasoning_effort = field("reasoning_effort")
                .and_then(Value::as_str)
                .unwrap_or("high")
                .into();
            let fields = ["image_max_bytes", "request_extra", "service_tier"]
                .map(|key| (key, field(key).cloned()));
            for (key, value) in fields {
                self.extra.remove(key);
                if let Some(value) = value {
                    self.extra.insert(key.into(), value);
                }
            }
        }
        if let Some(gw) = self.extra.get("gateway").filter(|g| !g.is_null()) {
            let base = gw["api_base"]
                .as_str()
                .context("Invalid gateway endpoint")?
                .trim_end_matches('/');
            let provider = gateway_provider(name, gw)?;
            let base = if provider == "anthropic" {
                gw["anthropic_api_base"]
                    .as_str()
                    .unwrap_or_else(|| base.strip_suffix("/v1").unwrap_or(base))
                    .trim_end_matches('/')
            } else {
                base
            };
            self.provider = provider.into();
            self.api_base = base.into();
            self.api_key_env = gw["api_key_env"].as_str().map(str::to_owned);
            if self.auth != "none" {
                self.auth = "api_key".into();
            }
        }
        self.model = name.into();
        Ok(())
    }

    fn account<'a>(&'a self, name: &str) -> Option<(&'a str, &'a str)> {
        self.extra.get("gateway")?["accounts"]
            .as_object()?
            .iter()
            .filter(|(k, _)| !k.is_empty() && name.len() > k.len() && name.starts_with(k.as_str()))
            .filter_map(|(k, v)| Some((k.as_str(), v.as_str()?)))
            .max_by_key(|(k, _)| k.len())
    }

    pub(crate) fn deployment(&self) -> Option<String> {
        let (prefix, account) = self.account(&self.model)?;
        Some(format!(
            "{}/{}@{account}",
            prefix.trim_end_matches('-'),
            &self.model[prefix.len()..]
        ))
    }

    pub(crate) fn catalog_name<'a>(&self, model: &'a str) -> &'a str {
        if let Some((prefix, _)) = self.account(model) {
            return &model[prefix.len()..];
        }
        if self.extra.get("gateway").is_some_and(Value::is_object) {
            if let Some(at) = ["gpt-", "claude-", "gemini-"]
                .iter()
                .filter_map(|p| model.find(p))
                .min()
            {
                return &model[at..];
            }
        }
        model
    }
}

impl SessionHandle {
    pub fn switch_model(&mut self, name: &str) -> Result<()> {
        if name == self.config.model {
            return Ok(());
        }
        let mut next = self.config.clone();
        next.select_model(name)?;
        self.set_connection(next, false)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gateway_routes_whole_families_only() {
        for model in [
            "team/Qwen3-Coder",
            "gw-prod-kimi-k3.1",
            "DEEPSEEK-v3",
            "Meta-Llama3",
            "Gemini-test",
            "gpt-oss:20b",
            "devstral-1",
            "moonshot",
            "Gemma3",
            "gw.ChatGLM4@x",
            "Grok-4",
            "MiniMax-M2",
        ] {
            assert_eq!(
                gateway_provider(model, &json!({})).unwrap(),
                "openai-chat",
                "{model}"
            );
        }
        for model in [
            "gpt-6",
            "qwen/team-model@kimi",
            "philosophy",
            "llamas",
            "aDeepSeek-3",
        ] {
            assert_eq!(
                gateway_provider(model, &json!({})).unwrap(),
                "openai-responses"
            );
        }
        assert_eq!(
            gateway_provider("team-CLAUDE-opus", &json!({})).unwrap(),
            "anthropic"
        );
    }

    #[test]
    fn gateway_exact_then_longest_prefix_before_pinning() {
        let mut cfg = SessionConfig::default();
        cfg.extra.insert(
            "gateway".into(),
            json!({"api_base":"https://example.org/v1/", "accounts":{"p-":"test"},
            "model_providers":{"*":"openai-chat", "p-*":"openai-responses", "p-long*":"anthropic",
                "p-long2":"openai-chat"}}),
        );
        cfg.select_model("p-long1").unwrap();
        assert_eq!(cfg.api_base, "https://example.org");
        assert_eq!(cfg.deployment().unwrap(), "p/long1@test");
        for (id, provider) in [
            ("p-long2", "openai-chat"),
            ("p-short", "openai-responses"),
            ("P-long", "openai-chat"),
        ] {
            cfg.select_model(id).unwrap();
            assert_eq!(cfg.api_base, "https://example.org/v1");
            assert_eq!(cfg.provider, provider);
        }
        for bad in [
            json!([]),
            json!({"a*b":"anthropic"}),
            json!({" x":"openai-chat"}),
            json!({"*":"auto"}),
        ] {
            cfg.extra.get_mut("gateway").unwrap()["model_providers"] = bad;
            assert!(validate_model_settings(&cfg.extra).is_err());
        }
    }
}
