//! The same slug can have a different wire protocol on a hosted endpoint.
use super::{json, SessionConfig, Value};

fn chat_fields(host: &str, slug: &str, effort: &str) -> Value {
    if effort.is_empty() {
        return json!({});
    }
    let at = |domain: &str| {
        host == domain || host.strip_suffix(domain).is_some_and(|s| s.ends_with('.'))
    };
    let family = |prefixes: &[&str]| prefixes.iter().any(|p| slug.starts_with(p));
    let off = matches!(effort, "none" | "off");
    let level = if off { "none" } else { effort };
    let named = || json!({"reasoning_effort":level});
    let optional = || if off { json!({}) } else { named() };
    let toggle = |enabled| json!({"thinking":{"type":if enabled {"enabled"} else {"disabled"}}});
    if at("openrouter.ai") {
        return json!({"reasoning":{"effort":level}});
    }
    if at("mistral.ai") && slug.starts_with("deepseek-v4") {
        return named();
    }
    if at("deepseek.com")
        || family(&[
            "deepseek-v4",
            "deepseek-v3.2",
            "deepseek-reasoner",
            "deepseek-flash",
        ])
    {
        let mut fields = toggle(!off);
        if !off && family(&["deepseek-v4", "deepseek-flash"]) {
            fields["reasoning_effort"] = json!(level);
        }
        return fields;
    }
    if slug.starts_with("kimi-k2.7") {
        return toggle(true);
    }
    if family(&["kimi-k2.5", "kimi-k2.6"]) {
        return toggle(!off);
    }
    if slug.starts_with("kimi-k3") {
        return optional();
    }
    if at("bigmodel.cn")
        || at("z.ai")
        || family(&[
            "glm-4.5", "glm-4.6", "glm-4.7", "glm-5", "glm-6", "glm-7", "glm-8", "glm-9",
        ])
    {
        let adaptive = family(&["glm-6", "glm-7", "glm-8", "glm-9"])
            || slug
                .strip_prefix("glm-5.")
                .and_then(|tail| tail.split('-').next()?.parse::<u32>().ok())
                .is_some_and(|n| n >= 3);
        let mut fields = toggle(adaptive || !off);
        if !off && (adaptive || slug.starts_with("glm-5.2")) {
            fields["reasoning_effort"] = json!(level);
        }
        return fields;
    }
    if slug == "minimax-m4"
        && matches!(
            host,
            "api.minimax.io" | "api.minimax.cn" | "api.minimaxi.com"
        )
    {
        return if crate::config::DEFAULT_EFFORTS.contains(&level) {
            named()
        } else {
            json!({})
        };
    }
    if slug.starts_with("minimax-m3.1") {
        return optional();
    }
    if slug.starts_with("minimax-m3") {
        return json!({"thinking":{"type": if off {"disabled"} else {"adaptive"}}});
    }
    if at("aliyuncs.com") || at("qwencloud.com") {
        let mut fields = json!({"enable_thinking":!off});
        if !off && family(&["qwen3.8", "qwen4"]) {
            fields["reasoning_effort"] = json!(level);
        }
        return fields;
    }
    if slug.starts_with("mistral-large-4")
        || at("generativelanguage.googleapis.com")
        || (at("groq.com") && slug.starts_with("gpt-oss"))
    {
        return optional();
    }
    if family(&[
        "mistral-medium-26",
        "mistral-medium-3",
        "gemini-2.5",
        "gemini-3",
        "gemini-4",
        "o1",
        "o3",
        "o4",
        "gpt-5",
        "gpt-6",
        "grok-3-mini",
        "grok-4",
        "qwen3",
        "qwen4",
    ]) {
        return named();
    }
    json!({})
}

pub(super) fn configure_chat(payload: &mut Value, cfg: &SessionConfig) {
    let slug = cfg
        .catalog_name(&cfg.model)
        .rsplit('/')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    if let Some(max_out) = cfg.max_output_tokens {
        let modern = ["o1", "o3", "o4", "gpt-5", "gpt-6"]
            .iter()
            .any(|p| slug.starts_with(p));
        payload[if modern {
            "max_completion_tokens"
        } else {
            "max_tokens"
        }] = json!(max_out);
    }
    let url = url::Url::parse(&cfg.api_base).ok();
    let host = url
        .as_ref()
        .and_then(url::Url::host_str)
        .unwrap_or_default();
    let fields = chat_fields(host, &slug, &cfg.reasoning_effort);
    let obj = payload.as_object_mut().unwrap();
    for (key, value) in fields
        .as_object()
        .into_iter()
        .chain(cfg.extra.get("request_extra").and_then(Value::as_object))
        .flatten()
    {
        // Never allow legacy overrides to replace the serialized history, tools or route.
        if !matches!(
            key.as_str(),
            "model" | "messages" | "input" | "tools" | "stream"
        ) {
            obj.insert(key.clone(), value.clone());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reasoning_respects_host_protocol_and_toggle_only_models() {
        for (host, slug, eff, expected) in [
            (
                "openrouter.ai",
                "deepseek-v4-pro",
                "xhigh",
                json!({"reasoning":{"effort":"xhigh"}}),
            ),
            (
                "api.mistral.ai",
                "deepseek-v4-pro",
                "off",
                json!({"reasoning_effort":"none"}),
            ),
            (
                "local",
                "deepseek-v4-pro",
                "high",
                json!({"thinking":{"type":"enabled"},"reasoning_effort":"high"}),
            ),
            (
                "api.deepseek.com",
                "deepseek-chat",
                "none",
                json!({"thinking":{"type":"disabled"}}),
            ),
            (
                "dashscope.aliyuncs.com",
                "qwen4",
                "high",
                json!({"enable_thinking":true,"reasoning_effort":"high"}),
            ),
            (
                "local",
                "glm-5.3",
                "none",
                json!({"thinking":{"type":"enabled"}}),
            ),
            (
                "local",
                "kimi-k2.5",
                "off",
                json!({"thinking":{"type":"disabled"}}),
            ),
            (
                "local",
                "minimax-m3",
                "low",
                json!({"thinking":{"type":"adaptive"}}),
            ),
            (
                "api.minimax.io",
                "minimax-m4",
                "max",
                json!({"reasoning_effort":"max"}),
            ),
            (
                "api.mistral.ai",
                "mistral-large-4",
                "medium",
                json!({"reasoning_effort":"medium"}),
            ),
            ("notopenrouter.ai", "unknown", "high", json!({})),
        ] {
            assert_eq!(chat_fields(host, slug, eff), expected, "{host} {slug}");
        }
    }
}
