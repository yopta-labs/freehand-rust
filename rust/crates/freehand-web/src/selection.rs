//! Bind a queued task to the connection the user picked. The outbox must never store
//! credentials, provider headers, gateway URLs or arbitrary profile fields.
use crate::workbench::{
    compute_models_scope, materialize_connections, session_config_from_connection_map,
};
use anyhow::{ensure, Context, Result};
use freehand_core::config::{
    lookup_model_metadata, SessionConfig, UserConfig, CONNECTION_CONFIG_KEYS,
};
use freehand_core::session::SessionHandle;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

pub(crate) fn connection(cfg: &SessionConfig) -> &str {
    cfg.extra
        .get("connection_id")
        .and_then(Value::as_str)
        .unwrap_or("current")
}

pub(crate) fn scope(cfg: &SessionConfig) -> String {
    compute_models_scope(
        connection(cfg),
        &cfg.provider,
        &cfg.api_base,
        cfg.api_key_env.as_deref(),
        &cfg.auth,
        cfg.extra.get("gateway"),
    )
}

fn profile_config(base: &SessionConfig, id: &str) -> Result<SessionConfig> {
    let (_, profiles) = materialize_connections(&UserConfig::try_load()?);
    let profile = profiles
        .get(id)
        .and_then(|p| p["config"].as_object())
        .context("Connection not found")?;
    let source = session_config_from_connection_map(id, profile);
    let mut settings = serde_json::to_value(base)?;
    let obj = settings.as_object_mut().unwrap();
    for &key in CONNECTION_CONFIG_KEYS {
        obj.remove(key);
        if let Some(value) = profile.get(key).filter(|v| !v.is_null()) {
            obj.insert(key.into(), value.clone());
        }
    }
    let mut cfg: SessionConfig = serde_json::from_value(settings)?;
    cfg.extra.insert("connection_id".into(), json!(id));
    cfg.provider = source.provider;
    cfg.api_base = source.api_base;
    cfg.auth = source.auth;
    cfg.api_key_env = source.api_key_env;
    cfg.model = source.model;
    cfg.initialize_model(profile)?;
    Ok(cfg)
}

pub(crate) fn configure(current: &SessionConfig, key: &str, body: &Value) -> Result<SessionConfig> {
    let mut cfg = if key == "connection" {
        let target = profile_config(
            current,
            body["value"].as_str().context("Select a connection")?,
        )?;
        ensure!(
            body["models_scope"] == scope(&target),
            "Connection changed. Select the connection again."
        );
        target
    } else {
        current.clone()
    };
    let read = |key: &str| {
        body[key]
            .as_str()
            .map(str::trim)
            .filter(|v| !v.is_empty() && v.len() <= 1024)
            .context("Invalid model or reasoning effort")
    };
    if key == "reasoning_effort" {
        cfg.reasoning_effort = read("value")?.into();
    } else {
        let model = read(if key == "connection" {
            "model"
        } else {
            "value"
        })?;
        let md = lookup_model_metadata(model);
        if cfg.model != model {
            cfg.select_model(model)?;
            if !md.efforts.is_empty()
                && !md.efforts.contains(&cfg.reasoning_effort)
                && cfg
                    .extra
                    .get("model_options")
                    .and_then(|v| v.get(model))
                    .and_then(|v| v.get("reasoning_effort"))
                    .is_none()
            {
                cfg.reasoning_effort = md.efforts.last().unwrap().clone();
            }
        }
    }
    Ok(cfg)
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(crate) struct Selection {
    pub connection: String,
    pub model: String,
    pub effort: String,
    scope: String,
    revision: String,
}

impl Selection {
    pub fn new(cfg: &SessionConfig) -> Self {
        let mut hash = Sha256::new();
        hash.update(json!([connection(cfg), &cfg.model, &cfg.reasoning_effort]).to_string());
        for &key in CONNECTION_CONFIG_KEYS {
            if let Some(v) = cfg.extra.get(key) {
                hash.update(key);
                hash.update(v.to_string());
            }
        }
        hash.update(
            json!([
                cfg.context_window,
                cfg.max_output_tokens,
                cfg.pricing_per_token,
                cfg.compaction
            ])
            .to_string(),
        );
        Self {
            connection: connection(cfg).into(),
            model: cfg.model.clone(),
            effort: cfg.reasoning_effort.clone(),
            scope: scope(cfg),
            revision: format!("{:x}", hash.finalize()),
        }
    }

    pub fn apply(&self, session: &mut SessionHandle) -> Result<()> {
        let current = &session.config;
        let changed = self.scope != scope(current);
        let mut next = if changed {
            configure(
                current,
                "connection",
                &json!({"value":self.connection,"model":self.model,"models_scope":self.scope}),
            )?
        } else if self.model != current.model {
            configure(current, "model", &json!({"value":self.model}))?
        } else {
            current.clone()
        };
        next.reasoning_effort = self.effort.clone();
        ensure!(
            self.revision == Self::new(&next).revision,
            "Queued settings changed. Take the message back and select the connection again."
        );
        if changed
            || next.model != current.model
            || next.reasoning_effort != current.reasoning_effort
        {
            session.set_connection(next, changed)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn queued_profile_cannot_be_redirected_by_an_edit_or_missing_connection() -> Result<()> {
        let _guard = crate::tests::env_lock().lock().await;
        let home = tempfile::tempdir()?;
        std::env::set_var("FREEHAND_HOME", home.path());
        let mut session = SessionHandle::create(freehand_core::session::CreateSessionOpts {
            no_project: true,
            ..Default::default()
        })?;
        session
            .config
            .extra
            .insert("region".into(), json!("other-region"));
        session
            .config
            .extra
            .insert("request_extra".into(), json!({"custom":true}));
        session.config.api_key_env = Some("PREVIOUS_PROVIDER".into());
        session.save_config()?;
        let mut u = UserConfig::default();
        u.connections.insert(
            "other".into(),
            json!({"config":{"provider":"anthropic","model":"second",
            "auth":"none","api_base":"https://old.invalid"}}),
        );
        u.save()?;
        let target = profile_config(&session.config, "other")?;
        let selected = configure(
            &session.config,
            "connection",
            &json!({"value":"other","model":"second",
            "models_scope":scope(&target)}),
        )?;
        assert!(selected.api_key_env.is_none());
        assert!(!selected.extra.contains_key("request_extra"));
        assert!(!selected.extra.contains_key("region"));
        let task = Selection::new(&selected);
        assert!(!serde_json::to_string(&task)?.contains("old.invalid"));
        let before = scope(&session.config);
        u.connections.get_mut("other").unwrap()["config"]["api_base"] =
            json!("https://new.invalid");
        u.save()?;
        assert!(task.apply(&mut session).is_err());
        u.connections.clear();
        u.save()?;
        assert!(task.apply(&mut session).is_err());
        assert_eq!(
            scope(&SessionHandle::load_dir(&session.dir)?.config),
            before
        );
        Ok(())
    }
}
