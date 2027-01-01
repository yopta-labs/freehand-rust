pub(crate) mod checkpoint;
mod rewind;
use crate::config::{
    default_api_base_for_provider, default_model_for_provider, ensure_dir_0700, find_git_root,
    freehand_home, write_atomic_0600, SessionConfig, UserConfig,
};
use crate::prompt::compose_session_prompt_file;
use anyhow::{anyhow, bail, Context, Result};
use rand::Rng;
pub use rewind::{RewindConfirmation, RewindPreview, RewindResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::fs::{self, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionRecord {
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default, deserialize_with = "deserialize_created_ts")]
    pub created: f64,
    #[serde(default)]
    pub interactive: bool,
    #[serde(default)]
    pub title: String,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub archived: bool,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

pub fn parse_created_timestamp(val: &Value) -> Option<f64> {
    match val {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                return None;
            }
            if let Ok(num) = trimmed.parse::<f64>() {
                return Some(num);
            }
            if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(trimmed) {
                return Some(dt.timestamp_millis() as f64 / 1000.0);
            }
            for fmt in ["%Y-%m-%dT%H:%M:%S%z", "%Y-%m-%dT%H:%M:%S%.f%z"] {
                if let Ok(dt) = chrono::DateTime::parse_from_str(trimmed, fmt) {
                    return Some(dt.timestamp_millis() as f64 / 1000.0);
                }
            }
            for fmt in ["%Y-%m-%dT%H:%M:%S", "%Y-%m-%d %H:%M:%S"] {
                if let Ok(ndt) = chrono::NaiveDateTime::parse_from_str(trimmed, fmt) {
                    return Some(ndt.and_utc().timestamp_millis() as f64 / 1000.0);
                }
            }
            None
        }
        _ => None,
    }
}

fn deserialize_created_ts<'de, D: serde::Deserializer<'de>>(
    d: D,
) -> std::result::Result<f64, D::Error> {
    let val = Value::deserialize(d)?;
    Ok(parse_created_timestamp(&val).unwrap_or(0.0))
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SessionMeta {
    #[serde(default)]
    pub session_id: String,
    #[serde(default)]
    pub turn: u64,
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub last_context_tokens: u64,
    #[serde(default)]
    pub cost_usd: f64,
    #[serde(default = "default_true")]
    pub cost_known: bool,
    #[serde(default)]
    pub t0: f64,
    #[serde(default)]
    pub transcript_edits: u64,
    #[serde(default)]
    pub commands_run: u64,
    #[serde(default = "default_idle")]
    pub status: String,
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

fn default_true() -> bool {
    true
}
fn default_idle() -> String {
    "idle".to_string()
}

/// Session totals, not the size of the latest request. Cached tokens are part of the input.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct TokenTotals {
    pub input_tokens: u64,
    pub cached_tokens: u64,
    pub output_tokens: u64,
}

impl TokenTotals {
    pub fn total(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

impl SessionMeta {
    pub fn token_totals(&self) -> TokenTotals {
        TokenTotals {
            input_tokens: self.input_tokens,
            cached_tokens: self.cached_tokens,
            output_tokens: self.output_tokens,
        }
    }

    pub fn set_token_totals(&mut self, usage: TokenTotals) {
        self.input_tokens = usage.input_tokens;
        self.cached_tokens = usage.cached_tokens;
        self.output_tokens = usage.output_tokens;
    }

    pub fn new(session_id: &str) -> Self {
        Self {
            session_id: session_id.to_string(),
            turn: 0,
            input_tokens: 0,
            cached_tokens: 0,
            output_tokens: 0,
            last_context_tokens: 0,
            cost_usd: 0.0,
            cost_known: true,
            t0: now_unix(),
            transcript_edits: 0,
            commands_run: 0,
            status: "idle".to_string(),
            extra: Map::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MessageTurnIndex {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub through_sha: Option<String>,
    pub items: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    pub text: String,
    pub time: f64,
}

#[derive(Debug, Clone)]
pub struct SessionHandle {
    pub id: String,
    pub dir: PathBuf,
    pub record: SessionRecord,
    pub config: SessionConfig,
    pub meta: SessionMeta,
}

// Reuse a single line buffer even for large outputs. Skip broken records without
// discarding subsequent events or loading an entire session journal at once.
pub(crate) fn read_jsonl<T: serde::de::DeserializeOwned>(
    path: &Path,
    mut visit: impl FnMut(T),
) -> Result<()> {
    let file = match fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e.into()),
    };
    let mut reader = BufReader::with_capacity(64 * 1024, file);
    let mut line = Vec::new();
    while reader.read_until(b'\n', &mut line)? != 0 {
        if let Ok(rec) = serde_json::from_slice(&line) {
            visit(rec);
        }
        line.clear();
    }
    Ok(())
}

pub fn sessions_root() -> PathBuf {
    let dir = freehand_home().join("sessions");
    let _ = ensure_dir_0700(&dir);
    dir
}

pub fn generate_session_id() -> String {
    let ts = chrono::Local::now().format("%Y%m%d-%H%M%S");
    let mut rng = rand::thread_rng();
    let suffix: u32 = rng.gen_range(0..0xFF_FFFF);
    format!("{ts}-{suffix:06x}")
}

#[derive(Debug, Clone, Default)]
pub struct CreateSessionOpts {
    pub cwd: Option<PathBuf>,
    pub no_project: bool,
    pub interactive: bool,
    pub web: bool,
    pub provider: Option<String>,
    pub model: Option<String>,
    pub api_base: Option<String>,
    pub api_key_env: Option<String>,
    pub effort: Option<String>,
}

impl SessionHandle {
    pub fn create(opts: CreateSessionOpts) -> Result<Self> {
        let user_cfg = UserConfig::try_load()?;
        crate::runtime_settings::validate_limits(&user_cfg.extra)?;
        let id = generate_session_id();
        let dir = sessions_root().join(&id);
        fs::create_dir(&dir)?;
        ensure_dir_0700(&dir)?;
        fs::create_dir_all(dir.join("log").join("outputs"))?;
        fs::create_dir_all(dir.join(".state"))?;

        let (workdir_path, record_cwd, project_path) = if opts.no_project {
            let ws = freehand_home().join("workspaces").join(&id);
            ensure_dir_0700(&ws)?;
            (ws, None, None)
        } else {
            let raw_cwd = opts
                .cwd
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
            let canon = fs::canonicalize(&raw_cwd).unwrap_or(raw_cwd);
            let proj = find_git_root(&canon).unwrap_or_else(|| canon.clone());
            (
                canon.clone(),
                Some(canon.to_string_lossy().to_string()),
                Some(proj.to_string_lossy().to_string()),
            )
        };

        let (active_cid, mut eff_conn) = user_cfg.effective_connection_config();
        let profile_provider = eff_conn
            .get("provider")
            .and_then(Value::as_str)
            .unwrap_or("openai-responses");
        let provider = opts
            .provider
            .unwrap_or_else(|| profile_provider.to_string());
        let profile_base = eff_conn
            .get("api_base")
            .and_then(Value::as_str)
            .unwrap_or_else(|| default_api_base_for_provider(profile_provider));
        let use_profile = provider == profile_provider
            && opts.api_base.as_deref().is_none_or(|base| {
                base.trim_end_matches('/') == profile_base.trim_end_matches('/')
            });
        if !use_profile {
            eff_conn.clear();
        }
        let conn_str = |k: &str| {
            eff_conn
                .get(k)
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        };
        let model = opts
            .model
            .or_else(|| conn_str("model"))
            .unwrap_or_else(|| default_model_for_provider(&provider).to_string());
        let api_base = opts
            .api_base
            .or_else(|| conn_str("api_base"))
            .unwrap_or_else(|| default_api_base_for_provider(&provider).to_string());
        let api_key_env = opts.api_key_env.or_else(|| conn_str("api_key_env"));
        let auth_mode = conn_str("auth").unwrap_or_else(|| "auto".to_string());
        let effort = conn_str("reasoning_effort").unwrap_or_else(|| "high".to_string());
        let progress_updates = user_cfg.progress_updates.unwrap_or(opts.interactive);

        let mut extra = Map::new();
        if use_profile {
            extra.insert("connection_id".into(), Value::String(active_cid));
        }
        if opts.no_project {
            extra.insert("project_instructions".into(), Value::Bool(false));
        } else if let Some(trusted) = user_cfg.is_project_trusted(&workdir_path) {
            extra.insert("project_instructions".into(), Value::Bool(trusted));
        }
        for k in [
            "gateway",
            "model_defaults",
            "model_options",
            "service_tier",
            "prompt_cache_key",
            "region",
            "azure_mode",
            "mid_turn_steering",
            "image_max_bytes",
            "request_extra",
            "stream_idle_timeout_ms",
        ] {
            if let Some(v) = eff_conn.get(k) {
                if !v.is_null() {
                    extra.insert(k.to_string(), v.clone());
                }
            }
        }

        for &key in crate::runtime_settings::SESSION_KEYS {
            if let Some(value) = user_cfg.extra.get(key).filter(|v| !v.is_null()) {
                extra.insert(key.into(), value.clone());
            }
        }
        let limit = |name: &str, default| {
            user_cfg
                .extra
                .get(name)
                .and_then(Value::as_u64)
                .unwrap_or(default)
        };
        let mut config = SessionConfig {
            provider,
            model,
            api_base,
            api_key_env,
            auth: auth_mode,
            workdir: workdir_path.to_string_lossy().to_string(),
            reasoning_effort: effort,
            bash_timeout_s: limit("bash_timeout_s", 120),
            tool_output_max_chars: limit("tool_output_max_chars", 40_000) as usize,
            context_window: None,
            max_output_tokens: None,
            status_line: true,
            progress_updates,
            interactive: opts.interactive,
            web: opts.web,
            compaction: eff_conn.get("compaction").cloned().filter(|v| !v.is_null()),
            pricing_per_token: eff_conn
                .get("pricing_per_token")
                .cloned()
                .and_then(|v| serde_json::from_value(v).ok()),
            max_turns: user_cfg.extra.get("max_turns").and_then(Value::as_u64),
            extra,
        };

        config.max_turns = config.model_call_limit();
        config.initialize_model(&eff_conn)?;
        if let Some(effort) = opts.effort {
            config.reasoning_effort = effort;
        }
        let record = SessionRecord {
            id: id.clone(),
            cwd: record_cwd,
            project: project_path,
            created: now_unix(),
            interactive: opts.interactive,
            title: String::new(),
            pinned: false,
            archived: false,
            extra: Map::new(),
        };

        let meta = SessionMeta::new(&id);

        let prompt_content = compose_session_prompt_file(opts.interactive, opts.web);
        write_atomic_0600(&dir.join("prompt.md"), prompt_content.as_bytes())?;
        write_atomic_0600(
            &dir.join("config.json"),
            &serde_json::to_vec_pretty(&config)?,
        )?;
        write_atomic_0600(
            &dir.join("session.json"),
            &serde_json::to_vec_pretty(&record)?,
        )?;
        write_atomic_0600(
            &dir.join(".state").join("meta.json"),
            &serde_json::to_vec_pretty(&meta)?,
        )?;
        write_atomic_0600(
            &dir.join("transcript.json"),
            serde_json::to_vec_pretty(&json!({ "items": [] }))?.as_slice(),
        )?;

        Ok(Self {
            id,
            dir,
            record,
            config,
            meta,
        })
    }

    pub fn load_dir(dir: &Path) -> Result<Self> {
        if !fs::symlink_metadata(dir)?.is_dir() {
            bail!("session directory does not exist: {}", dir.display());
        }
        let id = dir
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "session".into());

        let config_path = dir.join("config.json");
        let raw: Value = serde_json::from_slice(&fs::read(&config_path)?)
            .with_context(|| format!("invalid session configuration: {}", config_path.display()))?;
        let has_explicit_workdir = raw
            .get("workdir")
            .and_then(Value::as_str)
            .is_some_and(|s| !s.trim().is_empty());
        let mut config: SessionConfig = serde_json::from_value(raw)
            .with_context(|| format!("invalid session configuration: {}", config_path.display()))?;

        let mut record: SessionRecord =
            if let Some(record) = read_optional_json(&dir.join("session.json"))? {
                record
            } else {
                SessionRecord {
                    id: id.clone(),
                    cwd: Some(config.workdir.clone()),
                    project: Some(config.workdir.clone()),
                    created: file_mtime_f64(dir),
                    interactive: config.interactive,
                    title: String::new(),
                    pinned: false,
                    archived: false,
                    extra: Map::new(),
                }
            };
        if record.id.is_empty() {
            record.id = id.clone();
        }
        if record.created <= 0.0 {
            record.created = file_mtime_f64(dir);
        }
        if !has_explicit_workdir {
            if let Some(ref rec_cwd) = record.cwd {
                if !rec_cwd.trim().is_empty() {
                    config.workdir = rec_cwd.clone();
                }
            }
        }

        let meta_path = dir.join(".state").join("meta.json");
        let mut meta = if config
            .extra
            .get("max_cost_usd")
            .is_some_and(|v| !v.is_null())
        {
            // Old sessions can contain token totals without a bill. A missing ledger is
            // not evidence that the conversation was free, even after an application restart.
            let saved = read_optional_json::<Value>(&meta_path)?;
            let has_cost = saved.as_ref().is_some_and(|v| v["cost_usd"].is_number());
            let mut meta = saved
                .map(serde_json::from_value)
                .transpose()?
                .unwrap_or_else(|| SessionMeta::new(&id));
            if !has_cost
                && (meta.turn > 0
                    || meta.extra.contains_key("model_calls")
                    || meta.input_tokens > 0
                    || meta.output_tokens > 0
                    || dir.join("transcript.json").try_exists()?)
            {
                meta.cost_known = false;
            }
            meta
        } else {
            read_optional_json(&meta_path)?.unwrap_or_else(|| SessionMeta::new(&id))
        };
        if meta.session_id.is_empty() {
            meta.session_id = id.clone();
        }
        if meta.turn == 0 {
            if let Some(mc) = meta.extra.get("model_calls").and_then(|v| v.as_u64()) {
                meta.turn = mc;
            }
        }
        if meta.commands_run == 0 {
            if let Some(bc) = meta.extra.get("bash_calls").and_then(|v| v.as_u64()) {
                meta.commands_run = bc;
            }
        }

        Ok(Self {
            id,
            dir: dir.to_path_buf(),
            record,
            config,
            meta,
        })
    }

    /// Recover before selecting a connection, not just at admission. Otherwise a CLI opening
    /// a failed --effort change would mistake its own rollback for an external config edit.
    /// Passive directory scans use load_dir instead and never try to acquire a writer lock.
    pub fn open_dir(dir: &Path) -> Result<Self> {
        let _recovery = checkpoint::pending(dir)?
            .then(|| lock_session(dir))
            .transpose()?;
        Self::load_dir(dir)
    }

    pub fn load_by_id_or_prefix(id_prefix: &str) -> Result<Self> {
        let path = resolve_unique_dir(&sessions_root(), id_prefix)?;
        Self::open_dir(&path)
    }

    pub fn latest_for_cwd(cwd: &Path) -> Result<Self> {
        let canon = fs::canonicalize(cwd).unwrap_or_else(|_| cwd.to_path_buf());
        let target = canon.to_string_lossy().to_string();
        let all = list_all_sessions();
        for s in all {
            if s.record.cwd.as_deref() == Some(target.as_str()) || s.config.workdir == target {
                return Self::open_dir(&s.dir);
            }
        }
        Err(anyhow!("no previous session found in {}", canon.display()))
    }

    /// Update the session only at a turn boundary. In particular, never redirect an active request.
    pub fn set_connection(&mut self, mut config: SessionConfig, changed: bool) -> Result<()> {
        let _guard = lock_session(&self.dir)?;
        self.refresh_locked()?;
        if changed || config.provider != self.config.provider {
            let mut tm = crate::transcript::TranscriptManager::load_or_init(&self.dir)?;
            self.prepare_handoff(&mut tm, &mut config)?;
        }
        write_atomic_0600(
            &self.dir.join("config.json"),
            &serde_json::to_vec_pretty(&config)?,
        )?;
        self.config = config;
        Ok(())
    }

    pub(crate) fn prepare_handoff(
        &self,
        tm: &mut crate::transcript::TranscriptManager,
        config: &mut SessionConfig,
    ) -> Result<()> {
        tm.repair_tool_pairs(&self.config.provider, self.meta.turn)?;
        crate::handoff::for_connection(
            &config.provider,
            tm.materialize_for_wire(),
            tm.items.len(),
        )?;
        config
            .extra
            .insert("handoff_items".into(), json!(tm.items.len()));
        Ok(())
    }

    pub fn lock_current(&mut self) -> Result<SessionGuard> {
        let guard = SessionGuard {
            _locks: lock_session(&self.dir)?,
        };
        self.refresh_locked()?;
        Ok(guard)
    }

    /// Opening a chat is the user's explicit opportunity to see external changes before sending.
    pub fn reload_if_idle(&mut self) -> Result<()> {
        let _guard = lock_session(&self.dir)?;
        *self = Self::load_dir(&self.dir)?;
        Ok(())
    }

    pub(crate) fn refresh_locked(&mut self) -> Result<()> {
        let saved = Self::load_dir(&self.dir)?;
        anyhow::ensure!(
            serde_json::to_value(&saved.config)? == serde_json::to_value(&self.config)?,
            "Session settings changed. Reload this chat before sending."
        );
        *self = saved;
        Ok(())
    }

    pub fn save_config(&self) -> Result<()> {
        write_atomic_0600(
            &self.dir.join("config.json"),
            &serde_json::to_vec_pretty(&self.config)?,
        )
    }

    pub fn save_record(&self) -> Result<()> {
        write_atomic_0600(
            &self.dir.join("session.json"),
            &serde_json::to_vec_pretty(&self.record)?,
        )
    }

    pub fn save_meta(&self) -> Result<()> {
        write_atomic_0600(
            &self.dir.join(".state").join("meta.json"),
            &serde_json::to_vec_pretty(&self.meta)?,
        )
    }

    pub fn append_journal(&self, kind: &str, turn: u64, payload: Value) {
        let _ = self.write_journal(kind, turn, payload, false);
    }

    pub(crate) fn checkpoint_event(&self, kind: &str, payload: Value) -> Result<()> {
        self.write_journal(kind, self.meta.turn, payload, true)
            .context(
                "Could not save an execution checkpoint. Check session storage before continuing.",
            )
    }

    fn write_journal(&self, kind: &str, turn: u64, payload: Value, durable: bool) -> Result<()> {
        let log = self.dir.join("log");
        fs::create_dir_all(&log)?;
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options
            .read(true)
            .create(true)
            .append(true)
            .open(log.join("journal.jsonl"))?;
        // A crash mid-write must not consume the next checkpoint as part of a torn record.
        use std::io::{Read, Seek, SeekFrom};
        if file.metadata()?.len() > 0 {
            file.seek(SeekFrom::End(-1))?;
            let mut last = [0];
            file.read_exact(&mut last)?;
            if last[0] != b'\n' {
                file.write_all(b"\n")?;
            }
        }
        let mut obj = match payload {
            Value::Object(m) => m,
            _ => Map::new(),
        };
        obj.insert("ts".into(), json!(now_unix()));
        obj.insert("turn".into(), json!(turn));
        obj.insert("kind".into(), json!(kind));
        let mut line = serde_json::to_vec(&obj)?;
        line.push(b'\n');
        if durable {
            // No other checkpoint writer may append while we hold the session lock. A complete
            // but unflushed receipt is indistinguishable from acceptance on the next restart.
            let start = file.metadata()?.len();
            if let Err(err) = file.write_all(&line).and_then(|_| file.sync_data()) {
                file.set_len(start)
                    .context("Cannot roll back a failed journal append")?;
                return Err(err.into());
            }
        } else {
            file.write_all(&line)?;
        }
        Ok(())
    }

    pub fn read_journal_history(&self) -> Vec<Value> {
        let j_path = self.dir.join("log").join("journal.jsonl");
        let mut events = Vec::new();
        let mut pending_py_tool: Option<(String, Value, f64)> = None;

        let _ = read_jsonl(&j_path, |v: Value| {
            let kind = v.get("kind").and_then(|k| k.as_str()).unwrap_or("");
            let at = v.get("ts").and_then(|t| t.as_f64()).unwrap_or(0.0);

            if matches!(kind, "user" | "assistant" | "rewind" | "interrupt") {
                if let Some((t_name, t_args, t_at)) = pending_py_tool.take() {
                    events.push(json!({
                        "type": "tool",
                        "name": t_name,
                        "args": t_args,
                        "done": true,
                        "ok": false,
                        "status": "interrupted",
                        "output": "",
                        "at": t_at,
                    }));
                }
            }

            match kind {
                "user" => {
                    let raw_t = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    let clean_t = if raw_t.starts_with("<context>") {
                        raw_t
                            .split_once("</context>")
                            .map(|(_, r)| r.trim())
                            .unwrap_or("")
                    } else {
                        raw_t
                    };
                    events.push(json!({
                        "type": "user",
                        "queued": v["queued"] == true || v["context_only"] == true,
                        "text": clean_t,
                        "images": v.get("images").and_then(|i| i.as_u64()).unwrap_or(0),
                        "n": v.get("n").and_then(|n| n.as_u64()).unwrap_or(0),
                        "at": at,
                    }));
                }
                "thought" | "reasoning" => {
                    let t = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    if !t.is_empty() {
                        events.push(json!({
                            "type": "thought",
                            "text": t,
                            "at": at,
                        }));
                    }
                }
                "assistant" => {
                    let t = v.get("text").and_then(|t| t.as_str()).unwrap_or("");
                    if !t.is_empty() {
                        events.push(json!({
                            "type": "assistant",
                            "text": t,
                            "at": at,
                        }));
                    }
                }
                "tool" => {
                    pending_py_tool = None;
                    events.push(json!({
                        "type": "tool",
                        "name": v.get("name").and_then(|s| s.as_str()).unwrap_or("bash"),
                        "args": v.get("args").cloned().unwrap_or_else(|| json!({})),
                        "done": true,
                        "ok": v.get("ok").and_then(|b| b.as_bool()).unwrap_or(true),
                        "status": v.get("status").and_then(|s| s.as_str()).unwrap_or(""),
                        "output": v.get("output").and_then(|s| s.as_str()).unwrap_or(""),
                        "at": at,
                    }));
                }
                "tool_call" => {
                    let tool_name = v
                        .get("tool")
                        .or_else(|| v.get("name"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("bash")
                        .to_string();
                    let args_val = match v.get("args") {
                        Some(Value::String(s)) => {
                            serde_json::from_str::<Value>(s).unwrap_or_else(|_| json!({}))
                        }
                        Some(other) if other.is_object() => other.clone(),
                        _ => json!({}),
                    };
                    if tool_name == "finish" {
                        return;
                    }
                    pending_py_tool = Some((tool_name, args_val, at));
                }
                "tool_result" => {
                    let tool_name = v
                        .get("tool")
                        .or_else(|| v.get("name"))
                        .and_then(|s| s.as_str())
                        .unwrap_or("bash")
                        .to_string();
                    if tool_name == "finish" {
                        return;
                    }
                    let (p_name, p_args, p_at) = pending_py_tool
                        .take()
                        .unwrap_or_else(|| (tool_name, json!({}), at));
                    let killed = v.get("killed").and_then(|b| b.as_bool()).unwrap_or(false);
                    let exit_code = v.get("exit_code").and_then(|i| i.as_i64()).unwrap_or(0);
                    let dur = v.get("duration_s").and_then(|f| f.as_f64()).unwrap_or(0.0);
                    let ok = !killed && exit_code == 0;
                    let status = if killed {
                        format!("killed after {dur:.1}s")
                    } else if exit_code == 0 {
                        format!("{dur:.1}s")
                    } else {
                        format!("exit {exit_code} · {dur:.1}s")
                    };
                    let out_raw = v.get("output").and_then(|s| s.as_str()).unwrap_or("");
                    let output_text = read_python_tool_output(&self.dir, out_raw);
                    events.push(json!({
                        "type": "tool",
                        "name": p_name,
                        "args": p_args,
                        "done": true,
                        "ok": ok,
                        "status": status,
                        "output": output_text,
                        "at": p_at,
                    }));
                }
                "context_edit" | "transcript_edit" => {
                    events.push(json!({
                        "type": "context_edit",
                        "you": v.get("you").and_then(|b| b.as_bool()).unwrap_or(false),
                        "note": v.get("note").and_then(|s| s.as_str()).unwrap_or(""),
                        "tokens_before": v.get("tokens_before").cloned().unwrap_or(Value::Null),
                        "tokens_after": v.get("tokens_after").cloned().unwrap_or(Value::Null),
                        "at": at,
                    }));
                }
                "compaction" => {
                    events.push(json!({
                        "type": "compaction",
                        "note": v.get("note").and_then(|s| s.as_str()).unwrap_or(""),
                        "tokens_before": v.get("tokens_before").cloned().unwrap_or(Value::Null),
                        "tokens_after": v.get("tokens_after").cloned().unwrap_or(Value::Null),
                        "at": at,
                    }));
                }
                "rewind" => {
                    let keep_users = v.get("users").and_then(|u| u.as_u64()).unwrap_or(0) as usize;
                    let user_indices: Vec<usize> = events
                        .iter()
                        .enumerate()
                        .filter_map(|(idx, e)| {
                            if e["type"] == "user" && e["queued"] != true {
                                Some(idx)
                            } else {
                                None
                            }
                        })
                        .collect();
                    if keep_users < user_indices.len() {
                        events.truncate(user_indices[keep_users]);
                    }
                }
                "shell" => {
                    events.push(json!({
                        "type": "shell",
                        "command": v.get("command").and_then(|s| s.as_str()).unwrap_or(""),
                        "rc": v.get("rc").and_then(|i| i.as_i64()).unwrap_or(0),
                        "output": v.get("output").and_then(|s| s.as_str()).unwrap_or(""),
                        "shared": v.get("shared").and_then(|b| b.as_bool()).unwrap_or(false),
                        "at": at,
                    }));
                }
                "turn_end" => {
                    events.push(json!({
                        "type": "turn_end",
                        "status": v.get("status").and_then(|s| s.as_str()).unwrap_or("replied"),
                        "summary": v.get("summary").and_then(|s| s.as_str()).unwrap_or(""),
                        "elapsed_s": v.get("elapsed_s").and_then(|f| f.as_f64()).unwrap_or(0.0),
                        "at": at,
                    }));
                }
                _ => {}
            }
        });
        if let Some((t_name, t_args, t_at)) = pending_py_tool.take() {
            events.push(json!({
                "type": "tool",
                "name": t_name,
                "args": t_args,
                "done": true,
                "ok": false,
                "status": "interrupted",
                "output": "",
                "at": t_at,
            }));
        }
        events
    }

    pub fn load_messages_index(&self) -> Vec<MessageTurnIndex> {
        self.try_messages_index().unwrap_or_default()
    }

    fn try_messages_index(&self) -> Result<Vec<MessageTurnIndex>> {
        Ok(read_optional_json(&self.dir.join("messages.json"))?.unwrap_or_default())
    }

    pub fn append_message_index(
        &self,
        items_len: usize,
        commit: Option<String>,
        text: &str,
    ) -> Result<usize> {
        self.index_message(items_len, commit, text, None)
    }

    pub(crate) fn index_message(
        &self,
        items_len: usize,
        commit: Option<String>,
        text: &str,
        through_sha: Option<String>,
    ) -> Result<usize> {
        let mut list = self.try_messages_index()?;
        let idx = list.len();
        list.push(MessageTurnIndex {
            through_sha,
            items: items_len,
            commit,
            text: text.to_string(),
            time: now_unix(),
        });
        write_atomic_0600(
            &self.dir.join("messages.json"),
            &serde_json::to_vec_pretty(&list)?,
        )?;
        Ok(idx)
    }

    pub fn updated_ts(&self) -> f64 {
        let candidates = [
            self.dir.join("log").join("journal.jsonl"),
            self.dir.join("transcript.json"),
            self.dir.join("session.json"),
        ];
        candidates
            .iter()
            .map(|p| file_mtime_f64(p))
            .fold(self.record.created, f64::max)
    }

    pub fn fork(&self) -> Result<Self> {
        self.fork_after(None)
    }

    pub fn fork_after(&self, turn: Option<usize>) -> Result<Self> {
        let _guard = lock_session(&self.dir)?;
        let new_id = generate_session_id();
        let new_dir = sessions_root().join(&new_id);
        let staging = tempfile::Builder::new()
            .prefix(".fork-")
            .tempdir_in(sessions_root())?;
        copy_dir_recursive(&self.dir, staging.path())?;
        let mut forked = Self::load_dir(staging.path())?;
        let mut messages = forked.try_messages_index()?;
        if let Some(index) = turn {
            anyhow::ensure!(index < messages.len(), "No such turn to branch from");
            if index + 1 < messages.len() {
                forked.rewind_conversation(index + 1)?;
                messages.truncate(index + 1);
            }
        }
        // A fork shares the worktree, not the authority to undo any of the parent's work.
        if !messages.is_empty() {
            for message in &mut messages {
                message.commit = None;
            }
            write_atomic_0600(
                &staging.path().join("messages.json"),
                &serde_json::to_vec_pretty(&messages)?,
            )?;
        }
        forked.meta.extra.remove("failed_request");
        forked.id = new_id.clone();
        forked.record.id = new_id.clone();
        forked.record.created = now_unix();
        if !forked.record.title.is_empty() {
            forked.record.title = format!("{} (fork)", forked.record.title);
        }
        forked.meta.session_id = new_id;
        forked.save_record()?;
        forked.save_meta()?;
        fs::rename(staging.path(), &new_dir)?;
        forked.dir = new_dir;
        Ok(forked)
    }
}

pub fn list_all_sessions() -> Vec<SessionHandle> {
    let root = sessions_root();
    let Ok(entries) = fs::read_dir(root) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let p = entry.path();
        if !entry.file_name().to_string_lossy().starts_with('.')
            && entry.file_type().is_ok_and(|t| t.is_dir())
        {
            if let Ok(h) = SessionHandle::load_dir(&p) {
                out.push(h);
            }
        }
    }
    // Reading the same filesystem timestamps inside a sort comparator costs O(n log n)
    // stats and can even break the ordering if a worker updates its session mid-sort.
    out.sort_by_cached_key(|s| std::cmp::Reverse(s.updated_ts().to_bits()));
    out
}

pub(crate) fn read_optional_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>> {
    match fs::read(path) {
        Ok(bytes) => {
            Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
                format!("invalid JSON in {}", path.display())
            })?))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
    }
}

fn validate_session_id(id: &str) -> Result<()> {
    if id.is_empty()
        || !id
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-'))
    {
        bail!("invalid session ID");
    }
    Ok(())
}

pub(crate) fn resolve_unique_dir(root: &Path, prefix: &str) -> Result<PathBuf> {
    validate_session_id(prefix)?;
    let exact = root.join(prefix);
    if fs::symlink_metadata(&exact).is_ok_and(|m| m.is_dir()) {
        return Ok(exact);
    }
    let mut found = None;
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with(prefix)
            && validate_session_id(&name).is_ok()
            && entry.file_type()?.is_dir()
        {
            if found.is_some() {
                bail!("ambiguous session prefix '{prefix}'; use a longer prefix or the full ID");
            }
            found = Some(entry.path());
        }
    }
    found.ok_or_else(|| anyhow!("no session found matching '{prefix}'"))
}

pub(crate) struct SessionFileLock(fs::File);

impl Drop for SessionFileLock {
    fn drop(&mut self) {
        // A concurrent fork can keep the file open until exec. Release our lock at the end of
        // the operation, not when the last inherited descriptor happens to close.
        let _ = self.0.unlock();
    }
}

#[must_use]
pub struct SessionGuard {
    _locks: SessionLocks,
}

pub(crate) type SessionLocks = [SessionFileLock; 2];

pub(crate) fn lock_session(dir: &Path) -> Result<SessionLocks> {
    if !fs::symlink_metadata(dir)?.is_dir() {
        bail!("Session directory has moved.");
    }
    let state = dir.join(".state");
    match fs::create_dir(&state) {
        Ok(()) => {}
        Err(e)
            if e.kind() == std::io::ErrorKind::AlreadyExists
                && fs::symlink_metadata(&state)?.is_dir() => {}
        Err(e) => return Err(e.into()),
    }
    let acquire = |name: &str| -> Result<SessionFileLock> {
        let mut options = OpenOptions::new();
        options.create(true).read(true).write(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
        }
        let file = options.open(state.join(name))?;
        file.try_lock()
            .context("This session is busy in another Freehand process.")?;
        Ok(SessionFileLock(file))
    };
    let guards = [acquire("session.lock")?, acquire("checkpoint.lock")?];
    checkpoint::recover(dir)
        .map_err(|e| anyhow!("Cannot recover the last session checkpoint: {e:#}"))?;
    Ok(guards)
}

fn move_session(session_id: &str, to_trash: bool) -> Result<()> {
    validate_session_id(session_id)?;
    let sessions = sessions_root();
    let trash = freehand_home().join("trash");
    if to_trash {
        ensure_dir_0700(&trash)?;
    }
    for root in [&sessions, &trash] {
        if !fs::symlink_metadata(root)?.is_dir() {
            bail!("expected a session directory at {}", root.display());
        }
    }
    let (from, to) = if to_trash {
        (sessions, trash)
    } else {
        (trash, sessions)
    };
    let src = from.join(session_id);
    let dst = to.join(session_id);
    if !fs::symlink_metadata(&src).is_ok_and(|m| m.is_dir()) {
        bail!("session '{session_id}' not found in {}", from.display());
    }
    if !matches!(fs::symlink_metadata(&dst), Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
        bail!("cannot move session '{session_id}': destination already exists or is inaccessible");
    }
    let _guard = lock_session(&src)?;
    if to_trash {
        write_atomic_0600(&src.join(".trashed-at"), now_unix().to_string().as_bytes())?;
    }
    fs::rename(&src, &dst).with_context(|| format!("failed moving session {session_id}"))?;
    if !to_trash {
        let _ = fs::remove_file(dst.join(".trashed-at"));
    }
    Ok(())
}

pub fn trash_session(session_id: &str) -> Result<()> {
    move_session(session_id, true)
}

pub fn restore_trashed_session(session_id: &str) -> Result<()> {
    move_session(session_id, false)
}

fn copy_dir_recursive(src: &Path, dst: &Path) -> Result<()> {
    ensure_dir_0700(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let name = entry.file_name();
        // A fork never inherits another outbox's pending actions or attachments.
        if name == "session.lock"
            || name == "checkpoint.lock"
            || name == "snapshots.json"
            || name == "snapshots.git"
            || (src.ends_with(".state")
                && [
                    "outbox.json",
                    "outbox.lock",
                    "queue",
                    "overwritten_backup.json",
                    "workbench.json",
                    "staging-input",
                ]
                .iter()
                .any(|item| name == *item))
        {
            continue;
        }
        let s_path = entry.path();
        let d_path = dst.join(name);
        let kind = entry.file_type()?;
        if kind.is_dir() {
            copy_dir_recursive(&s_path, &d_path)?;
        } else if kind.is_file() {
            fs::copy(&s_path, &d_path)?;
        }
    }
    Ok(())
}

pub fn read_python_tool_output(session_dir: &Path, raw_output: &str) -> String {
    if raw_output.is_empty() {
        return String::new();
    }
    let Some(name) = Path::new(raw_output).file_name() else {
        return raw_output.to_string();
    };
    let outputs = session_dir.join("log").join("outputs");
    let file_path = outputs.join(name);
    if ![session_dir.join("log"), outputs]
        .iter()
        .all(|p| fs::symlink_metadata(p).is_ok_and(|m| m.is_dir()))
        || !fs::symlink_metadata(&file_path).is_ok_and(|m| m.is_file())
    {
        return raw_output.to_string();
    }
    let Ok(bytes) = fs::read(&file_path) else {
        return String::new();
    };
    let text = String::from_utf8_lossy(&bytes);
    let body = if text.starts_with("$ ") {
        text.split_once('\n').map(|(_, rest)| rest).unwrap_or("")
    } else {
        text.as_ref()
    };
    let chars: Vec<char> = body.chars().collect();
    if chars.len() > 40_000 {
        let head: String = chars[..20_000].iter().collect();
        let tail: String = chars[chars.len() - 20_000..].iter().collect();
        format!(
            "{head}\n… [{} chars truncated] …\n{tail}",
            chars.len() - 40_000
        )
    } else {
        body.to_string()
    }
}

pub fn now_unix() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

fn file_mtime_f64(path: &Path) -> f64 {
    fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}

#[cfg(all(test, unix))]
#[test]
fn session_locks_are_released_even_with_inherited_descriptors() {
    let dir = tempfile::tempdir().unwrap();
    let locks = lock_session(dir.path()).unwrap();
    // Like fork before exec, dup keeps the same open file description alive.
    let inherited = locks.each_ref().map(|lock| lock.0.try_clone().unwrap());
    assert!(lock_session(dir.path()).is_err());
    drop(locks);
    let next = lock_session(dir.path()).unwrap();
    drop(inherited);
    assert!(lock_session(dir.path()).is_err());
    drop(next);
    assert!(lock_session(dir.path()).is_ok());
}
