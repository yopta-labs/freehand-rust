//! Runtime limits belong to the session, not to one particular provider.
use crate::session::SessionHandle;
use anyhow::{ensure, Context, Result};
use glob::Pattern;
use serde::Deserialize;
use serde_json::{Map, Value};
use std::path::Path;
use tokio::process::Command;

pub(crate) const SESSION_KEYS: &[&str] = &[
    "request_max_retries",
    "stream_max_retries",
    "unbounded_connection_retries",
    "retry_budget_s",
    "max_cost_usd",
    "shell_environment_policy",
];

pub fn validate_limits(values: &Map<String, Value>) -> Result<()> {
    for (name, value) in values.iter().filter(|(_, v)| !v.is_null()) {
        let valid = match name.as_str() {
            "request_max_retries" | "stream_max_retries" => {
                value.as_u64().is_some_and(|n| n <= u32::MAX as u64)
            }
            "retry_budget_s" | "max_cost_usd" => {
                value.as_f64().is_some_and(|n| n >= 0. && n.is_finite())
            }
            "stream_idle_timeout_ms" => value
                .as_u64()
                .is_some_and(|n| (1..=86_400_000).contains(&n)),
            "bash_timeout_s" => value.as_u64().is_some_and(|n| (1..=86_400).contains(&n)),
            "max_turns" | "tool_output_max_chars" => value.as_u64().is_some_and(|n| n > 0),
            "unbounded_connection_retries" => value.is_boolean(),
            "shell_environment_policy" => ShellPolicy::parse(value).is_ok(),
            _ => continue,
        };
        ensure!(valid, "Invalid setting: {name}");
    }
    Ok(())
}

impl SessionHandle {
    pub(crate) fn check_cost_limit(&self) -> Result<()> {
        let Some(limit) = self
            .config
            .extra
            .get("max_cost_usd")
            .filter(|v| !v.is_null())
        else {
            return Ok(());
        };
        let limit = limit.as_f64().context("Invalid max_cost_usd")?;
        ensure!(
            self.meta.cost_known && self.meta.cost_usd >= 0.,
            "Cannot enforce max_cost_usd: previous session costs are unknown."
        );
        ensure!(
            self.meta.cost_usd < limit,
            "Session cost limit reached (max_cost_usd: ${limit})."
        );
        Ok(())
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ShellPolicy {
    inherit: Option<String>,
    ignore_default_excludes: Option<bool>,
    exclude: Vec<String>,
    include_only: Vec<String>,
    set: Map<String, Value>,
}

const CORE: &[&str] = &[
    "HOME",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "LOGNAME",
    "PATH",
    "SHELL",
    "TERM",
    "TMPDIR",
    "USER",
    "TZ",
    "FREEHAND_HOME",
    "FREEHAND_SESSION",
];

impl ShellPolicy {
    fn parse(value: &Value) -> Result<Self> {
        let mut policy: Self = serde_json::from_value(value.clone())?;
        ensure!(
            matches!(
                policy.inherit.as_deref(),
                None | Some("all" | "core" | "none")
            ),
            "Invalid inherit"
        );
        if policy.ignore_default_excludes == Some(false) {
            policy
                .exclude
                .extend(["*KEY*".into(), "*SECRET*".into(), "*TOKEN*".into()]);
        }
        for pattern in policy.exclude.iter().chain(&policy.include_only) {
            Pattern::new(pattern)?;
        }
        for (k, v) in &policy.set {
            ensure!(
                !k.is_empty()
                    && !k.contains(['=', '\0'])
                    && !v.is_object()
                    && !v.is_array()
                    && !v.as_str().is_some_and(|s| s.contains('\0')),
                "Invalid set"
            );
        }
        Ok(policy)
    }
}

/// Filter inherited variables, including FREEHAND_SESSION, before explicit user additions.
/// This is environment hygiene, not a sandbox for commands running as the same user.
pub fn configure_shell(cmd: &mut Command, session: &Path, policy: Option<&Value>) -> Result<()> {
    let Some(value) = policy.filter(|v| !v.is_null() && !v.as_object().is_some_and(Map::is_empty))
    else {
        cmd.env("FREEHAND_SESSION", session).arg("-lc");
        return Ok(());
    };
    let policy = ShellPolicy::parse(value)
        .map_err(|_| anyhow::anyhow!("Invalid shell_environment_policy"))?;
    let compile = |list: &[String]| {
        list.iter()
            .map(|s| Pattern::new(&s.to_ascii_uppercase()))
            .collect::<Result<Vec<_>, _>>()
    };
    let exclude = compile(&policy.exclude)?;
    let only = compile(&policy.include_only)?;
    // Login profiles can silently re-export variables that were just removed.
    cmd.env_clear().arg("-c");
    let vars = std::env::vars_os().chain(std::iter::once((
        "FREEHAND_SESSION".into(),
        session.as_os_str().to_owned(),
    )));
    for (k, v) in vars {
        let key = k.to_string_lossy().to_ascii_uppercase();
        if policy.inherit.as_deref() == Some("none")
            || (policy.inherit.as_deref() == Some("core") && !CORE.contains(&key.as_str()))
            || exclude.iter().any(|p| p.matches(&key))
            || (!only.is_empty() && !only.iter().any(|p| p.matches(&key)))
        {
            continue;
        }
        cmd.env(k, v);
    }
    for (k, v) in policy.set.into_iter().filter(|(_, v)| !v.is_null()) {
        cmd.env(
            k,
            v.as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| v.to_string()),
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn invalid_limits_and_policies_cannot_fall_back_to_defaults() {
        for invalid in [
            json!({"bash_timeout_s":0}),
            json!({"stream_max_retries":1.5}),
            json!({"retry_budget_s":-1}),
            json!({"shell_environment_policy":{"exclude":"FH_*"}}),
            json!({"max_cost_usd":"zero"}),
            json!({"shell_environment_policy":{"include_only":["["]}}),
        ] {
            assert!(validate_limits(invalid.as_object().unwrap()).is_err());
        }
        let valid = json!({"retry_budget_s":0.125,"request_max_retries":0,"max_cost_usd":0});
        validate_limits(valid.as_object().unwrap()).unwrap();
    }
}
