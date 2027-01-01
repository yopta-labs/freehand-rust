use crate::auth::resolve_credential;
use crate::bash::{bash_tool_spec, execute_bash_with_policy, parse_bash_args};
use crate::calltrace::CallTrace;
use crate::compaction::{
    archive_pre_compaction_items, build_compacted_transcript_items, build_summary_prompt,
    effective_compaction_threshold, estimate_history, fingerprint, is_context_overflow_error,
    prepare_compaction, resolve_compaction_settings, CompactionOutcome, PendingCompaction,
    RequestSize, COMPACTION_SYSTEM_PROMPT,
};
use crate::config::{lookup_pricing, UserConfig};
use crate::hooks::{run_post_bash_hooks, run_pre_bash_hooks, run_turn_end_hooks};
use crate::prompt::{build_context_block, render_runtime_prompt};
use crate::providers::{
    call_provider_with_options, ProviderError, StreamDelta, TokenUsage, ToolCallRequest,
};
use crate::questions;
use crate::session::checkpoint::Checkpoint;
use crate::session::{SessionHandle, SessionLocks, TokenTotals};
use crate::snapshots::{ChangedFileInfo, SnapshotLimit, SnapshotManager};
use crate::steering::{Steer, Steering};
use crate::timings::{self, TurnTimings};
use crate::transcript::{TranscriptEditOutcome, TranscriptManager};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum AgentEvent {
    User {
        text: String,
        images: usize,
        pictures: Vec<String>,
        turn_index: usize,
        #[serde(default)]
        operation: String,
    },
    SteeringChanged,
    Steered {
        id: String,
        pictures: Vec<String>,
        live: bool,
    },
    ModelCall {
        turn: u64,
    },
    Usage(TokenTotals),
    TextDelta(String),
    ReplyImages(Value),
    ReasoningDelta(String),
    BlockEnd,
    ToolStart {
        call_id: String,
        name: String,
        args: Value,
    },
    ToolOutput {
        delta: String,
    },
    ToolEnd {
        call_id: String,
        name: String,
        output: String,
        ok: bool,
        status: String,
    },
    ContextEdit {
        note: String,
        tokens_before: Option<u64>,
        tokens_after: Option<u64>,
        by_user: bool,
    },
    CompactionStart,
    Compaction {
        note: String,
    },
    TransportFallback {
        message: String,
        detail: String,
    },
    ImageWarning,
    SnapshotWarning {
        detail: String,
    },
    Changes {
        files: Vec<ChangedFileInfo>,
        commit: Option<String>,
        to: Option<String>,
    },
    Retry {
        reason: String,
        status: Option<u16>,
        wait_s: f64,
        attempt: u32,
    },
    Title {
        title: String,
    },
    TurnEnd {
        status: String,
        summary: String,
        elapsed_s: f64,
        #[serde(default)]
        timings: TurnTimings,
    },
}

#[derive(Debug, Clone, Default)]
pub struct UserTurnInput {
    pub text: String,
    pub image_data_urls: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct TurnResult {
    pub status: String,
    pub final_reply: String,
    pub elapsed_s: f64,
    pub turns_used: u64,
}

fn is_prompt_refusal(err: &anyhow::Error) -> bool {
    matches!(
        err.downcast_ref::<ProviderError>(),
        Some(ProviderError::InvalidPrompt { .. })
    )
}

pub struct Agent {
    pub session: SessionHandle,
    pub transcript: TranscriptManager,
    pub snapshots: SnapshotManager,
    steering: Option<Arc<Steering>>,
    pub question_host: Option<Arc<dyn questions::Host>>,
    ws_disabled: bool,
    pub queue_id: Option<String>,
    // Queue admission and actual execution may be hours apart. Journal ts still measures execution.
    pub sent_at: Option<f64>,
    // A one-turn choice must never leak to config.json, including during handoff or compaction.
    pub turn_effort: Option<String>,
    // Reading the ledger, admitting a message or retry, and consuming its budget share one lock.
    turn_lock: Option<SessionLocks>,
    retry: bool,
    save_settings: bool,
}

impl Agent {
    pub fn new(mut session: SessionHandle) -> Result<Self> {
        let _guard = crate::session::lock_session(&session.dir)?;
        session.refresh_locked()?;
        Self::from_locked(session)
    }

    /// Keep the same admission lock from reading settings and history through the first turn.
    pub fn prepare_turn(mut session: SessionHandle) -> Result<Self> {
        let guard = crate::session::lock_session(&session.dir)?;
        session.refresh_locked()?;
        let mut agent = Self::from_locked(session)?;
        agent.turn_lock = Some(guard);
        Ok(agent)
    }

    pub fn resume_settings(&mut self, model: Option<&str>, effort: Option<&str>) -> Result<()> {
        anyhow::ensure!(self.turn_lock.is_some() && !self.retry, "Turn not admitted");
        let mut next = self.session.config.clone();
        if let Some(model) = model.filter(|v| *v != next.model) {
            next.select_model(model)?;
            if next.provider != self.session.config.provider {
                self.session
                    .prepare_handoff(&mut self.transcript, &mut next)?;
            }
            self.save_settings = true;
        }
        if let Some(level) = effort {
            next.reasoning_effort = level.into();
            self.save_settings = true;
        }
        self.session.config = next;
        Ok(())
    }

    fn from_locked(session: SessionHandle) -> Result<Self> {
        let transcript = TranscriptManager::load_or_init(&session.dir)?;
        let workdir = PathBuf::from(&session.config.workdir);
        let snapshots = SnapshotManager::new(&workdir, &session.dir, &session.id);
        Ok(Self {
            session,
            transcript,
            snapshots,
            steering: None,
            question_host: None,
            ws_disabled: false,
            queue_id: None,
            sent_at: None,
            turn_effort: None,
            turn_lock: None,
            retry: false,
            save_settings: false,
        })
    }

    fn retry_marker(
        session: &SessionHandle,
        transcript_sha: &str,
        id: &str,
        effort: Option<&str>,
    ) -> Result<Value> {
        let config_sha = Sha256::digest(serde_json::to_vec(&session.config)?);
        let mut marker = json!({"id":id, "session":session.id, "turn":session.meta.turn,
            "transcript":transcript_sha, "config":hex::encode(config_sha)});
        if let Some(level) = effort {
            marker["turn_effort"] = json!(level);
        }
        Ok(marker)
    }

    /// A retry must continue the failed provider step, never rewind the user's turn. An old
    /// button in another window must not submit a different transcript or use a new endpoint.
    pub fn prepare_retry(dir: &std::path::Path, id: &str) -> Result<Self> {
        let guard = crate::session::lock_session(dir)?;
        let session = SessionHandle::load_dir(dir)?;
        let sha = hex::encode(Sha256::digest(fs::read(
            TranscriptManager::transcript_path(dir),
        )?));
        let effort = session
            .meta
            .extra
            .get("failed_request")
            .and_then(|v| v["turn_effort"].as_str())
            .map(str::to_owned);
        anyhow::ensure!(
            !id.is_empty()
                && session.meta.status == "idle"
                && session.meta.extra.get("failed_request")
                    == Some(&Self::retry_marker(&session, &sha, id, effort.as_deref())?),
            "This failed request is no longer current."
        );
        let mut agent = Self::from_locked(session)?;
        anyhow::ensure!(
            !agent.transcript.items.is_empty() && agent.transcript.transcript_sha == sha,
            "This failed request is no longer current."
        );
        // A client can reopen immediately after the controller broadcasts turn_resume. The
        // journal must already invalidate the old retry button, even during a slow Git snapshot.
        agent.session.checkpoint_event("turn_resume", json!({}))?;
        agent.turn_lock = Some(guard);
        agent.retry = true;
        agent.turn_effort = effort;
        Ok(agent)
    }

    pub fn reload_snapshots(&mut self) {
        let workdir = PathBuf::from(&self.session.config.workdir);
        self.snapshots = SnapshotManager::new(&workdir, &self.session.dir, &self.session.id);
    }

    pub fn attach_steer_channel(&mut self) -> Arc<Steering> {
        self.steering.get_or_insert_with(Default::default).clone()
    }

    pub fn set_steering(&mut self, inbox: Arc<Steering>) {
        self.steering = Some(inbox);
    }

    pub fn take_pending_steers(&mut self) -> Vec<String> {
        let Some(inbox) = self.steering.take() else {
            return vec![];
        };
        inbox.drain(true).into_iter().map(|msg| msg.text).collect()
    }

    fn handoff_items(&self) -> usize {
        self.session
            .config
            .extra
            .get("handoff_items")
            .and_then(Value::as_u64)
            .unwrap_or_default() as usize
    }

    fn has_updates(&self) -> bool {
        self.steering.as_ref().is_some_and(|s| s.has_pending())
    }

    fn record_update(
        &self,
        checkpoint: Checkpoint,
        msg: Steer,
        live: bool,
        emit: &impl Fn(AgentEvent),
    ) -> Result<()> {
        let attachments = crate::attachments::capture(&self.session.dir, &msg.images)?;
        checkpoint.commit(
            &self.session,
            "user",
            json!({"text": msg.text, "images": msg.images.len(), "attachments": attachments, "queued": true,
                "queue_id": msg.id, "sent_at": msg.sent_at}),
        )?;
        emit(AgentEvent::Steered {
            id: msg.id,
            live,
            pictures: attachments.into_iter().map(|p| p.name).collect(),
        });
        Ok(())
    }

    // Only at a complete tool boundary, after compaction, so no user input splits a call/result pair.
    fn add_updates(&mut self, emit: &impl Fn(AgentEvent)) -> Result<()> {
        let Some(inbox) = &self.steering else {
            return Ok(());
        };
        for msg in inbox.drain(false) {
            let checkpoint = Checkpoint::begin(&self.session.dir)?;
            self.transcript.push_user_message(
                &self.session.config.provider,
                &msg.text,
                &msg.images,
            );
            self.transcript.save_user_turn()?;
            self.record_update(checkpoint, msg, false, emit)?;
        }
        Ok(())
    }

    /// Explicitly compacts the conversation context now, archiving the full pre-compaction transcript
    /// to `<session_dir>/log/outputs/compaction-<turn:04>-<hex>.json`, summarizing older items via the model,
    /// keeping recent items intact, updating `transcript.json`, and emitting `CompactionStart` + `Compaction`.
    pub async fn compact_now(
        &mut self,
        events_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
        cancel: CancellationToken,
    ) -> Result<Option<CompactionOutcome>> {
        let emit = |ev: AgentEvent| {
            if let Some(tx) = &events_tx {
                let _ = tx.send(ev);
            }
        };
        let _guard = crate::session::lock_session(&self.session.dir)?;
        self.session.refresh_locked()?;
        self.transcript = TranscriptManager::load_or_init(&self.session.dir)?;
        let mut trace = CallTrace::open_for_session_dir(&self.session.dir).ok();
        self.compact_internal(None, "manual", trace.as_mut(), &emit, cancel)
            .await
    }

    fn snapshot_warning(&self, err: &anyhow::Error, emit: &impl Fn(AgentEvent)) {
        // Git errors may contain arbitrary paths and command arguments, not safe journal text.
        let detail = err
            .downcast_ref::<SnapshotLimit>()
            .map(ToString::to_string)
            .unwrap_or_else(|| "Could not save the file snapshot.".to_owned());
        self.session.append_journal(
            "snapshot_warning",
            self.session.meta.turn,
            json!({"detail":detail}),
        );
        emit(AgentEvent::SnapshotWarning { detail });
    }

    /// Executes one full interactive or headless user turn (potentially many ReAct model+bash iterations)
    /// until the model replies without calling `bash`, hits `max_turns`, errors, or is interrupted.
    pub async fn run_turn(
        &mut self,
        user_input: Option<UserTurnInput>,
        events_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
        cancel: CancellationToken,
    ) -> Result<TurnResult> {
        timings::scoped(self.run_turn_inner(user_input, events_tx, cancel)).await
    }

    async fn run_turn_inner(
        &mut self,
        user_input: Option<UserTurnInput>,
        events_tx: Option<mpsc::UnboundedSender<AgentEvent>>,
        cancel: CancellationToken,
    ) -> Result<TurnResult> {
        let resuming = std::mem::take(&mut self.retry);
        let turn_effort = self.turn_effort.take();
        let _guard = match self.turn_lock.take() {
            Some(guard) => {
                anyhow::ensure!(
                    !resuming || user_input.is_none(),
                    "Cannot append a message on retry"
                );
                guard
            }
            None => {
                let guard = crate::session::lock_session(&self.session.dir)?;
                self.session.refresh_locked()?;
                guard
            }
        };
        let turn_started = Instant::now();
        let emit = |ev: AgentEvent| {
            if let Some(tx) = &events_tx {
                let _ = tx.send(ev);
            }
        };

        let mut trace = CallTrace::open_for_session_dir(&self.session.dir).ok();
        let user_cfg = UserConfig::try_load()?;
        crate::runtime_settings::validate_limits(&self.session.config.extra)?;

        // 1. Check for external/user edits to transcript.json between turns
        self.process_transcript_edit(true, trace.as_mut(), &emit);

        let repaired = self
            .transcript
            .repair_tool_pairs(&self.session.config.provider, self.session.meta.turn)?;
        if repaired > 0 {
            self.session.append_journal(
                "tool_result_repair",
                self.session.meta.turn,
                json!({"added":repaired}),
            );
        }

        let admission = user_input
            .as_ref()
            .map(|_| Checkpoint::begin(&self.session.dir))
            .transpose()?;
        // 2. Take shadow-git pre-turn snapshot and push user message
        // A retry starts a new file boundary. Edits made offline belong to the user.
        let label = if resuming {
            Some("Try again")
        } else {
            user_input.as_ref().map(|input| input.text.as_str())
        };
        let checkpoint = label.map_or(Ok(None), |text| self.snapshots.checkpoint(text));
        let checkpoint_commit = checkpoint
            .as_ref()
            .ok()
            .and_then(Option::as_ref)
            .map(|cp| cp.commit.clone());
        if let (Some(input), Some(admission)) = (user_input, admission) {
            if self.save_settings {
                self.session.save_config()?;
                self.save_settings = false;
            }
            if self.handoff_items() > self.transcript.items.len() {
                self.session
                    .config
                    .extra
                    .insert("handoff_items".into(), json!(self.transcript.items.len()));
                self.session.save_config()?;
            }
            let is_fresh = self.transcript.items.is_empty();
            let wire_user_text = if is_fresh {
                let workdir = PathBuf::from(&self.session.config.workdir);
                let trusted = user_cfg.project_instructions_enabled(&self.session.config);
                let ctx = build_context_block(&workdir, trusted, &user_cfg);
                format!("{ctx}{}", input.text)
            } else {
                input.text.clone()
            };

            let boundary = self.transcript.items.len();
            self.transcript.push_user_message(
                &self.session.config.provider,
                &wire_user_text,
                &input.image_data_urls,
            );
            self.transcript.save_user_turn()?;
            // Include the submitted message: its saved digest identifies the exact prefix without
            // serializing the whole history a second time. Rewind excludes the message itself.
            let turn_idx = self.session.index_message(
                boundary,
                checkpoint_commit.clone(),
                &input.text,
                Some(self.transcript.transcript_sha.clone()),
            )?;

            self.session.meta.extra.remove("failed_request");
            self.session.meta.status = "running".into();
            self.session.save_meta()?;
            let attachments =
                crate::attachments::capture(&self.session.dir, &input.image_data_urls)?;
            let operation = admission.operation().to_owned();
            admission.commit(
                &self.session,
                "user",
                json!({
                    "text": input.text,
                    "images": input.image_data_urls.len(),
                    "attachments": attachments,
                    "n": turn_idx,
                    "queue_id": self.queue_id.take(),
                    "sent_at": self.sent_at.take(),
                }),
            )?;
            if is_fresh && !self.session.config.interactive {
                let _ = crate::config::write_atomic_0600(
                    &self.session.dir.join("task.md"),
                    wire_user_text.as_bytes(),
                );
            }
            // Auto-title session from first user message if untitled
            if self.session.record.title.trim().is_empty() && !input.text.trim().is_empty() {
                let title = derive_title(&input.text);
                self.session.record.title = title.clone();
                let _ = self.session.save_record();
                emit(AgentEvent::Title { title });
            }

            emit(AgentEvent::User {
                text: input.text,
                images: input.image_data_urls.len(),
                pictures: attachments.into_iter().map(|p| p.name).collect(),
                turn_index: turn_idx,
                operation,
            });
        } else {
            self.session.meta.extra.remove("failed_request");
            self.session.meta.status = "running".into();
            self.session.save_meta()?;
        }

        if let Err(err) = checkpoint {
            self.snapshot_warning(&err, &emit);
        }
        let current_user = std::env::var("USER")
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "user".into());

        let interactive = self.session.config.interactive;
        let questions = self
            .question_host
            .clone()
            .filter(|_| interactive && user_cfg.request_user_input.unwrap_or(true));
        let mut tools = vec![bash_tool_spec(&current_user, interactive)];
        if questions.is_some() {
            tools.push(questions::spec());
        }
        let tool_spec = Value::Array(tools);
        let mut step_turns = 0u64;
        let mut final_reply = String::new();
        let mut overflow_compacted_this_step = false;
        let mut restored_this_step = false;
        let mut warned_images = false;
        let end_status: String;

        loop {
            if cancel.is_cancelled() {
                end_status = "interrupted".into();
                break;
            }
            if self
                .session
                .config
                .model_call_limit()
                .is_some_and(|max| step_turns >= max)
            {
                end_status = "stopped_max_turns".into();
                break;
            }

            // Detect any transcript.json edit right before model call
            self.process_transcript_edit(false, trace.as_mut(), &emit);

            let system_prompt = render_runtime_prompt(
                &self.session.dir,
                &self.session.config.provider,
                self.session.config.progress_updates,
                questions.is_some(),
            );
            let cfg = &self.session.config;
            let comp_settings = resolve_compaction_settings(cfg);
            let threshold =
                effective_compaction_threshold(cfg, &comp_settings, cfg.compaction.is_some());
            // The threshold can be enabled between turns, including after a restart.
            // Record usage independently, but only validate a prefix when a limit applies.
            let size = RequestSize::new(cfg, &system_prompt, &tool_spec);
            if let Some(limit) = threshold {
                let tokens = size.estimate(
                    &self.transcript.items,
                    self.session.meta.extra.get("compaction_usage"),
                );
                if tokens > limit && !restored_this_step {
                    if let Err(err) = self
                        .compact_internal(
                            Some(tokens),
                            "threshold",
                            trace.as_mut(),
                            &emit,
                            cancel.clone(),
                        )
                        .await
                    {
                        if is_prompt_refusal(&err) {
                            end_status = "stopped_refusal".into();
                            final_reply = format!("Context compaction: {err}");
                            break;
                        }
                    }
                }
            }

            if let Err(e) = self.session.check_cost_limit() {
                end_status = "stopped_max_cost".into();
                final_reply = e.to_string();
                break;
            }
            let cred = match resolve_credential(&self.session.config).await {
                Ok(c) => c,
                Err(e) => {
                    end_status = "error".into();
                    final_reply = e.to_string();
                    break;
                }
            };

            if self.has_updates()
                && (step_turns > 0
                    || !crate::ws_responses::should_use_ws_responses(
                        &self.session.config,
                        true,
                        self.ws_disabled,
                    ))
            {
                self.add_updates(&emit)?;
            }
            timings::preparing(false);
            let (items, skipped) = self.transcript.wire_images(cred.is_chatgpt_plan);
            if skipped > 0 && !warned_images {
                self.session.append_journal(
                    "image_warning",
                    self.session.meta.turn,
                    json!({"skipped":skipped}),
                );
                emit(AgentEvent::ImageWarning);
                warned_images = true;
            }
            let wire_items = crate::handoff::for_connection(
                &self.session.config.provider,
                items,
                self.handoff_items(),
            )?;

            let next_turn_no = self.session.meta.turn + 1;
            emit(AgentEvent::ModelCall { turn: next_turn_no });

            let (delta_tx, mut delta_rx) = mpsc::unbounded_channel::<StreamDelta>();
            let events_clone = events_tx.clone();
            let forward_handle = tokio::spawn(async move {
                while let Some(d) = delta_rx.recv().await {
                    if let Some(tx) = &events_clone {
                        let ev = match d {
                            StreamDelta::Text(s) => AgentEvent::TextDelta(s),
                            StreamDelta::Reasoning(s) => AgentEvent::ReasoningDelta(s),
                            StreamDelta::BlockEnd => AgentEvent::BlockEnd,
                            StreamDelta::SteeringChanged => AgentEvent::SteeringChanged,
                        };
                        let _ = tx.send(ev);
                    }
                }
            });

            let retry_tx = events_tx.clone();
            let fallback_tx = events_tx.clone();
            let mut request_config = std::borrow::Cow::Borrowed(&self.session.config);
            if let Some(level) = &turn_effort {
                request_config.to_mut().reasoning_effort.clone_from(level);
            }
            let provider_res = call_provider_with_options(
                &request_config,
                &cred,
                &system_prompt,
                &wire_items,
                &tool_spec,
                &self.session.id,
                next_turn_no,
                trace.as_mut(),
                self.steering.as_deref(),
                &mut self.ws_disabled,
                delta_tx,
                |attempt, status, wait_s, detail| {
                    if let Some(tx) = &retry_tx {
                        let _ = tx.send(AgentEvent::Retry {
                            reason: detail.chars().take(200).collect(),
                            status,
                            wait_s,
                            attempt,
                        });
                    }
                },
                |msg, detail| {
                    if let Some(tx) = &fallback_tx {
                        let _ = tx.send(AgentEvent::TransportFallback {
                            message: msg.to_string(),
                            detail: detail.to_string(),
                        });
                    }
                },
                cancel.clone(),
            )
            .await;

            let _ = forward_handle.await;

            let pending = self.pending_compaction();
            let turn_out = match provider_res {
                Ok(out) => {
                    overflow_compacted_this_step = false;
                    restored_this_step = false;
                    self.transcript.mark_call_accepted()?;
                    self.session.meta.extra.remove("pending_compaction");
                    out
                }
                Err(err @ ProviderError::InvalidPrompt { .. }) => {
                    end_status = "stopped_refusal".into();
                    final_reply = format!("Model request: {err}");
                    break;
                }
                Err(ProviderError::Cancelled) => {
                    end_status = "interrupted".into();
                    break;
                }
                Err(ref err)
                    if pending.is_some()
                        && (is_context_overflow_error(err)
                            || matches!(err, ProviderError::TranscriptRejected { .. })) =>
                {
                    // Do not immediately resubmit the restored over-limit history or bill another summary.
                    self.restore_compaction(pending.unwrap(), &emit)?;
                    end_status = "error".into();
                    final_reply = format!(
                        "The provider rejected the compacted conversation. Restored the original. {err}"
                    );
                    break;
                }
                Err(ref err) if is_context_overflow_error(err) && !overflow_compacted_this_step => {
                    overflow_compacted_this_step = true;
                    match self
                        .compact_internal(None, "overflow", trace.as_mut(), &emit, cancel.clone())
                        .await
                    {
                        Ok(Some(_)) => continue,
                        Err(e) if is_prompt_refusal(&e) => {
                            end_status = "stopped_refusal".into();
                            final_reply = format!("Context compaction: {e}");
                        }
                        _ => {
                            end_status = "error".into();
                            final_reply = err.to_string();
                        }
                    }
                    break;
                }
                Err(ProviderError::TranscriptRejected { status, body })
                    if self.transcript.edited_pending && !restored_this_step =>
                {
                    if let Err(error) = self.transcript.revert_to_last_good() {
                        end_status = "error".into();
                        final_reply =
                            format!("Could not restore the last accepted transcript: {error}");
                        break;
                    }
                    if self.session.config.extra.contains_key("handoff_items") {
                        // A rollback can restore a longer, pre-compaction foreign prefix.
                        self.session
                            .config
                            .extra
                            .insert("handoff_items".into(), json!(self.transcript.items.len()));
                        self.session.save_config()?;
                    }
                    restored_this_step = true;
                    self.session.meta.last_context_tokens = self.transcript.estimated_tokens();
                    let short_err: String = body.chars().take(1500).collect();
                    let note = format!(
                        "[harness] the API rejected your edited transcript (HTTP {status}); \
                         the last accepted transcript was restored. Error: {short_err}"
                    );
                    self.transcript
                        .push_harness_note(&self.session.config.provider, &note);
                    self.transcript.save(true)?;
                    self.session.append_journal(
                        "context_edit",
                        self.session.meta.turn,
                        json!({ "you": false, "note": note }),
                    );
                    emit(AgentEvent::ContextEdit {
                        note,
                        tokens_before: None,
                        tokens_after: None,
                        by_user: false,
                    });
                    continue;
                }
                Err(e) => {
                    end_status = "error".into();
                    final_reply = e.to_string();
                    break;
                }
            };

            // Update counters & cost
            self.session.meta.turn += 1;
            step_turns += 1;
            Self::apply_usage(&mut self.session, &turn_out.usage, cred.is_chatgpt_plan);
            self.session.meta.last_context_tokens = match turn_out.context_input_tokens {
                0 => self.transcript.estimated_tokens(),
                tokens => tokens,
            };
            if turn_out.context_input_tokens > 0 {
                self.session.meta.extra.insert(
                    "compaction_usage".into(),
                    size.checkpoint(&self.transcript, turn_out.context_input_tokens),
                );
            } else {
                self.session.meta.extra.remove("compaction_usage");
            }
            self.session.save_meta()?;
            emit(AgentEvent::Usage(self.session.meta.token_totals()));

            // A successful chained response already contains this user item in its transcript.
            let applied = self
                .steering
                .as_ref()
                .and_then(|s| s.take_applied())
                .map(|msg| Ok::<_, anyhow::Error>((Checkpoint::begin(&self.session.dir)?, msg)))
                .transpose()?;
            self.transcript.items.extend(turn_out.new_transcript_items);
            self.transcript
                .save_append(turn_out.tool_calls.is_empty())?;
            if let Some((checkpoint, msg)) = applied {
                self.record_update(checkpoint, msg, true, &emit)?;
            }

            // Record thought & assistant text in journal
            if !turn_out.reasoning_text.trim().is_empty() {
                self.session.append_journal(
                    "thought",
                    self.session.meta.turn,
                    json!({ "text": turn_out.reasoning_text }),
                );
            }
            if !turn_out.assistant_text.trim().is_empty() {
                let mut reply = json!({ "text": turn_out.assistant_text });
                if turn_out.assistant_text.contains("![") {
                    let images = crate::reply_images::capture(
                        &self.session.dir,
                        std::path::Path::new(&self.session.config.workdir),
                        &turn_out.assistant_text,
                    );
                    if images.as_object().is_some_and(|m| !m.is_empty()) {
                        emit(AgentEvent::ReplyImages(images.clone()));
                    }
                    reply["reply_images"] = images;
                }
                self.session
                    .append_journal("assistant", self.session.meta.turn, reply);
                final_reply = turn_out.assistant_text.clone();
            }

            if turn_out.tool_calls.is_empty() {
                if self.has_updates() {
                    continue;
                }
                end_status = "replied".into();
                break;
            }

            let workdir = PathBuf::from(&self.session.config.workdir);
            for (idx, tc) in turn_out.tool_calls.iter().enumerate() {
                // Never start the rest of a batch planned before the user's new instructions.
                if cancel.is_cancelled() || self.has_updates() {
                    self.close_cancelled_calls(&turn_out.tool_calls[idx..]);
                    break;
                }

                let args_val: Value = serde_json::from_str(&tc.arguments)
                    .unwrap_or_else(|_| json!({ "raw": tc.arguments }));

                // Persist intent before hooks or the shell can produce any side effects.
                self.session.checkpoint_event(
                    "tool_call",
                    json!({
                        "call_id":tc.call_id, "name":tc.name, "args":args_val,
                    }),
                )?;
                emit(AgentEvent::ToolStart {
                    call_id: tc.call_id.clone(),
                    name: tc.name.clone(),
                    args: args_val.clone(),
                });

                let tool_started = Instant::now();
                let question = questions.as_deref().filter(|_| tc.name == questions::NAME);
                let (output_for_model, ok, status_label) = if let Some(host) = question {
                    questions::execute(host, &args_val, &cancel).await
                } else if tc.name != "bash" {
                    let msg = format!("[harness] unavailable tool '{}'.", tc.name);
                    (msg, false, "invalid tool".to_string())
                } else {
                    match parse_bash_args(&tc.arguments, self.session.config.bash_timeout_s) {
                        Err(err) => {
                            let msg = format!("[harness] invalid bash arguments: {err}");
                            (msg, false, "invalid args".to_string())
                        }
                        Ok(bargs) => {
                            if let Some(veto_reason) = run_pre_bash_hooks(
                                &user_cfg,
                                &self.session.config,
                                &self.session.id,
                                &workdir,
                                &bargs.command,
                            )
                            .await
                            {
                                (
                                    format!(
                                        "[harness] command blocked by pre_bash hook: {veto_reason}"
                                    ),
                                    false,
                                    "blocked by hook".to_string(),
                                )
                            } else if cancel.is_cancelled() || self.has_updates() {
                                // A pre-bash hook may have taken long enough for an update to arrive.
                                (
                                    "[interrupted by the user before this finished]".into(),
                                    false,
                                    "not started".into(),
                                )
                            } else {
                                let (live_tx, mut live_rx) = mpsc::unbounded_channel::<String>();
                                let ev_clone = events_tx.clone();
                                let tail_handle = tokio::spawn(async move {
                                    while let Some(delta) = live_rx.recv().await {
                                        if let Some(tx) = &ev_clone {
                                            let _ = tx.send(AgentEvent::ToolOutput { delta });
                                        }
                                    }
                                });

                                let exec_res = execute_bash_with_policy(
                                    &bargs,
                                    &workdir,
                                    &self.session.dir,
                                    self.session.meta.turn,
                                    idx + 1,
                                    self.session.config.tool_output_max_chars,
                                    Some(live_tx),
                                    cancel.clone(),
                                    self.session.config.extra.get("shell_environment_policy"),
                                )
                                .await;

                                let _ = tail_handle.await;

                                match exec_res {
                                    Ok(outcome) => {
                                        self.session.meta.commands_run += 1;
                                        run_post_bash_hooks(
                                            &user_cfg,
                                            &self.session.config,
                                            &self.session.id,
                                            &workdir,
                                            &bargs.command,
                                            outcome.exit_code.unwrap_or(-1),
                                            outcome.duration_s,
                                        )
                                        .await;
                                        (outcome.output_for_model, outcome.ok, outcome.status_label)
                                    }
                                    Err(err) => (
                                        format!("[harness] failed running bash: {err}"),
                                        false,
                                        "spawn error".to_string(),
                                    ),
                                }
                            }
                        }
                    }
                };

                // Human response time must not inflate command performance metrics.
                if question.is_none() {
                    timings::tool_done(tool_started);
                }
                self.transcript.push_tool_result(
                    &self.session.config.provider,
                    &tc.call_id,
                    &output_for_model,
                );

                self.session.checkpoint_event(
                    "tool",
                    json!({
                        "call_id": tc.call_id,
                        "name": tc.name,
                        "args": args_val,
                        "ok": ok,
                        "status": status_label,
                        "output": output_for_model,
                    }),
                )?;

                emit(AgentEvent::ToolEnd {
                    call_id: tc.call_id.clone(),
                    name: tc.name.clone(),
                    output: output_for_model,
                    ok,
                    status: status_label,
                });
            }

            self.process_transcript_edit(false, trace.as_mut(), &emit);
            if cancel.is_cancelled() {
                self.transcript.save_append(true)?;
                end_status = "interrupted".into();
                break;
            }

            // Append Freehand's signature post-turn meter line!
            if self.session.config.status_line {
                let meter = self.format_status_line();
                self.transcript
                    .push_harness_note(&self.session.config.provider, &meter);
            }

            self.transcript.save_append(true)?;
            let _ = self.session.save_meta();
        }

        // Finalize shadow-git turn snapshot & emit file changes summary
        if checkpoint_commit.is_some() {
            match self.snapshots.finish_checkpoint() {
                Ok(Some((start_sha, end_sha))) => {
                    if let Ok(files) = self.snapshots.changed_files(&start_sha, &end_sha) {
                        if !files.is_empty() {
                            emit(AgentEvent::Changes {
                                files,
                                commit: Some(start_sha),
                                to: Some(end_sha),
                            });
                        }
                    }
                }
                Ok(None) => self.snapshot_warning(&anyhow::anyhow!("Missing checkpoint"), &emit),
                Err(err) => self.snapshot_warning(&err, &emit),
            }
        }

        let elapsed_s = turn_started.elapsed().as_secs_f64();
        let timings = timings::take();
        self.session.meta.status = "idle".into();
        // Only a clean stop at a model boundary is resumable. A tool execution or storage
        // failure returns early, without a marker. Refusals and interruptions are terminal.
        let mut retry_id = None;
        if end_status == "error" && !self.transcript.items.is_empty() {
            let id = uuid::Uuid::new_v4().simple().to_string();
            let marker = Self::retry_marker(
                &self.session,
                &self.transcript.transcript_sha,
                &id,
                turn_effort.as_deref(),
            )?;
            self.session
                .meta
                .extra
                .insert("failed_request".into(), marker);
            retry_id = Some(id);
        }
        self.session.save_meta()?;

        if !self.session.config.interactive && !final_reply.is_empty() {
            let _ = fs::write(self.session.dir.join("log").join("result.md"), &final_reply);
        }

        self.session.append_journal(
            "turn_end",
            self.session.meta.turn,
            json!({
                "status": end_status,
                "retry_id": retry_id,
                "summary": final_reply,
                "elapsed_s": elapsed_s,
                "timings": timings,
            }),
        );

        let workdir = PathBuf::from(&self.session.config.workdir);
        run_turn_end_hooks(
            &user_cfg,
            &self.session.config,
            &self.session.id,
            &workdir,
            &end_status,
            self.session.meta.turn,
            &final_reply,
            elapsed_s,
        )
        .await;

        emit(AgentEvent::TurnEnd {
            status: end_status.clone(),
            summary: final_reply.clone(),
            elapsed_s,
            timings,
        });

        Ok(TurnResult {
            status: end_status,
            final_reply,
            elapsed_s,
            turns_used: step_turns,
        })
    }

    fn close_cancelled_calls(&mut self, pending: &[ToolCallRequest]) {
        for call in pending {
            self.transcript.push_tool_result(
                &self.session.config.provider,
                &call.call_id,
                "[interrupted by the user before this finished]",
            );
        }
    }

    fn pending_compaction(&self) -> Option<PendingCompaction> {
        if !self.transcript.edited_pending {
            return None;
        }
        PendingCompaction::matching(
            self.session.meta.extra.get("pending_compaction"),
            &self.transcript.items,
        )
    }

    fn reject_summary(&mut self, key: &str, note: &str, emit: &impl Fn(AgentEvent)) -> Result<()> {
        self.session
            .meta
            .extra
            .insert("rejected_compaction".into(), json!(key));
        self.session.save_meta()?;
        self.session.append_journal(
            "compaction_failed",
            self.session.meta.turn,
            json!({"note":note}),
        );
        emit(AgentEvent::Compaction {
            note: note.to_owned(),
        });
        Ok(())
    }

    fn restore_compaction(
        &mut self,
        pending: PendingCompaction,
        emit: &impl Fn(AgentEvent),
    ) -> Result<()> {
        if let Some(name) = pending.edited_archive {
            // Another edit was awaiting acceptance before compaction. Its own rollback checkpoint
            // is still needed, so restore that edit from the private archive, plus any new input.
            let name = std::path::Path::new(&name);
            anyhow::ensure!(
                name.file_name() == Some(name.as_os_str()),
                "Invalid compaction archive"
            );
            let raw = fs::read(self.session.dir.join("log/outputs").join(name))?;
            let mut original = crate::transcript::parse_transcript_bytes(&raw)?;
            original.extend_from_slice(&self.transcript.items[pending.count..]);
            crate::transcript::validate_tool_pairs(&original)?;
            self.transcript.items = original;
            self.transcript.save(false)?;
        } else {
            // save_user_turn also appends late steering to this snapshot.
            self.transcript.revert_to_last_good()?;
        }
        if let Some(prefix) = pending.handoff {
            self.session
                .config
                .extra
                .insert("handoff_items".into(), json!(prefix));
            self.session.save_config()?;
        }
        self.session.meta.extra.remove("pending_compaction");
        self.session.meta.last_context_tokens = estimate_history(&self.transcript.items);
        self.reject_summary(
            &pending.key,
            "Compacted context rejected. Restored the previous history.",
            emit,
        )
    }

    async fn compact_internal(
        &mut self,
        threshold_tokens: Option<u64>,
        reason: &str,
        mut trace: Option<&mut CallTrace>,
        emit: &impl Fn(AgentEvent),
        cancel: CancellationToken,
    ) -> Result<Option<CompactionOutcome>> {
        let settings = resolve_compaction_settings(&self.session.config);
        if self.pending_compaction().is_some() {
            return Ok(None);
        }
        let force = threshold_tokens.is_none();
        let tokens_before =
            threshold_tokens.unwrap_or_else(|| estimate_history(&self.transcript.items));
        let Some(prepared) =
            prepare_compaction(&self.transcript.items, settings.keep_recent_tokens, force)
        else {
            return Ok(None);
        };

        let cfg = &self.session.config;
        // Follow-ups in the retained tail do not change what we ask the summarizer to process.
        let key = fingerprint((
            &cfg.provider,
            &cfg.model,
            &cfg.api_base,
            &prepared.previous_summary,
            &prepared.history,
            &prepared.split_prefix,
        ));
        if self
            .session
            .meta
            .extra
            .get("rejected_compaction")
            .and_then(Value::as_str)
            == Some(&key)
        {
            return Ok(None);
        }
        let original_sha = self.transcript.transcript_sha.clone();
        let cut_index = prepared.cut_index;

        emit(AgentEvent::CompactionStart);

        self.session.check_cost_limit()?;
        let cred = resolve_credential(&self.session.config).await?;
        let mut summary_parts: Vec<String> = Vec::new();
        let mut ws_off = true;
        let mut previous = prepared.previous_summary.as_str();
        for (slice, is_split) in [(prepared.history, false), (prepared.split_prefix, true)] {
            if slice.is_empty() {
                continue;
            }
            self.session.check_cost_limit()?;
            // A long single turn may have a split prefix but no preceding complete turns.
            let prev = std::mem::take(&mut previous);
            timings::preparing(true);
            let prompt_text = build_summary_prompt(slice, prev, is_split);
            let sum_wire = [crate::transcript::text_message(
                &self.session.config.provider,
                prompt_text,
            )];

            let (dummy_tx, _dummy_rx) = mpsc::unbounded_channel();
            let out = call_provider_with_options(
                &self.session.config,
                &cred,
                COMPACTION_SYSTEM_PROMPT,
                &sum_wire,
                &Value::Null,
                &self.session.id,
                self.session.meta.turn,
                trace.as_deref_mut(),
                None,
                &mut ws_off,
                dummy_tx,
                |_, _, _, _| {},
                |_, _| {},
                cancel.clone(),
            )
            .await?;

            Self::apply_usage(&mut self.session, &out.usage, cred.is_chatgpt_plan);
            self.session.save_meta()?;
            emit(AgentEvent::Usage(self.session.meta.token_totals()));
            // The archive and replacement cover both slices. Never commit half a checkpoint.
            if cancel.is_cancelled() {
                return Ok(None);
            }
            if out.assistant_text.trim().is_empty() || !out.tool_calls.is_empty() {
                summary_parts.clear();
                break;
            }
            summary_parts.push(out.assistant_text.trim().to_string());
        }

        let summary = summary_parts.join("\n\n");
        if summary.trim().is_empty() {
            self.reject_summary(&key, "No usable summary. Kept the original history.", emit)?;
            return Ok(None);
        }

        // Ensure no concurrent manual edit happened while summarizing
        let _ = self.transcript.load_if_edited();
        if self.transcript.transcript_sha != original_sha {
            return Ok(None);
        }

        let original_items = &self.transcript.items;
        let handoff = self.handoff_items();
        let kept = &original_items[cut_index..];
        let foreign = handoff.saturating_sub(cut_index).min(kept.len());
        // Converted history has its reasoning removed by handoff. Preserve its native offsets here.
        let mut replacement = build_compacted_transcript_items(
            &self.session.config.provider,
            &summary,
            &kept[foreign..],
        );
        replacement.splice(1..1, kept[..foreign].iter().cloned());
        let tokens_after = estimate_history(&replacement);
        if tokens_after >= tokens_before || tokens_after >= estimate_history(original_items) {
            self.reject_summary(
                &key,
                "Summary did not reduce context. Kept the original history.",
                emit,
            )?;
            return Ok(None);
        }
        crate::transcript::validate_tool_pairs(&replacement)?;

        let archive_path = archive_pre_compaction_items(
            &self.session.dir,
            self.session.meta.turn,
            original_items,
        )?;

        if let Some(tr) = trace {
            let _ = tr.record_edit(
                self.session.meta.turn,
                "compaction",
                original_items,
                &replacement,
            );
        }

        let old_items = original_items.len();
        let new_items = replacement.len();
        let edited_archive = self.transcript.edited_pending.then(|| {
            archive_path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned()
        });
        self.transcript.items = replacement;
        self.transcript.edited_pending = true;
        self.transcript.save(false)?;
        let pending = PendingCompaction {
            key,
            count: new_items,
            prefix: fingerprint(&self.transcript.items),
            handoff: (handoff > 0).then_some(handoff),
            edited_archive,
        };
        self.session
            .meta
            .extra
            .insert("pending_compaction".into(), serde_json::to_value(pending)?);
        if handoff > 0 {
            self.session.config.extra.insert(
                "handoff_items".into(),
                json!(if foreign == 0 { 0 } else { foreign + 1 }),
            );
            self.session.save_config()?;
        }
        self.session.meta.last_context_tokens = tokens_after;
        self.session.meta.transcript_edits += 1;
        self.session.save_meta()?;

        let note = format!(
            "Compacted context ({old_items} → {new_items} items, ~{} → ~{} tokens)",
            fmt_commas(tokens_before),
            fmt_commas(tokens_after),
        );

        self.session.append_journal(
            "compaction",
            self.session.meta.turn,
            json!({
                "note": note,
                "reason": reason,
                "tokens_before": tokens_before,
                "tokens_after": tokens_after,
                "estimated_tokens_after": tokens_after,
                "old_items": old_items,
                "new_items": new_items,
                "archive": archive_path.to_string_lossy(),
            }),
        );

        emit(AgentEvent::Compaction { note: note.clone() });

        Ok(Some(CompactionOutcome {
            tokens_before,
            tokens_after,
            old_items,
            new_items,
            archive_path,
            summary,
            note,
        }))
    }

    fn process_transcript_edit(
        &mut self,
        by_user: bool,
        trace: Option<&mut CallTrace>,
        emit: &impl Fn(AgentEvent),
    ) {
        match self.transcript.load_if_edited() {
            TranscriptEditOutcome::Unchanged => {}
            TranscriptEditOutcome::Invalid { error } => {
                let note = format!(
                    "[harness] transcript.json was edited but could not be loaded ({error}); \
                     the previous transcript is used."
                );
                self.transcript
                    .push_harness_note(&self.session.config.provider, &note);
                emit(AgentEvent::ContextEdit {
                    note,
                    tokens_before: None,
                    tokens_after: None,
                    by_user,
                });
            }
            TranscriptEditOutcome::Adopted {
                before_items,
                after_items,
                tail_items,
                tokens_before,
                tokens_after,
            } => {
                if let (Some(tr), Some((before_vec, after_vec))) =
                    (trace, self.transcript.take_last_edit_pair())
                {
                    let when = if by_user { "between turns" } else { "mid-turn" };
                    let _ = tr.record_edit(self.session.meta.turn, when, &before_vec, &after_vec);
                }
                self.session.meta.transcript_edits += 1;
                self.session.meta.last_context_tokens = tokens_after;
                let tail_clause = if tail_items > 0 {
                    format!("; the {tail_items} items of the current turn were appended after them")
                } else {
                    String::new()
                };
                let harness_note = format!(
                    "[harness] loaded your edited transcript.json ({before_items} -> {after_items} items{tail_clause})."
                );
                if !by_user {
                    self.transcript
                        .push_harness_note(&self.session.config.provider, &harness_note);
                }
                let ui_note = format!("Edited context ({before_items} → {after_items} items)");
                self.session.append_journal(
                    "context_edit",
                    self.session.meta.turn,
                    json!({
                        "you": by_user,
                        "note": ui_note,
                        "tokens_before": tokens_before,
                        "tokens_after": tokens_after,
                    }),
                );
                emit(AgentEvent::ContextEdit {
                    note: ui_note,
                    tokens_before: Some(tokens_before),
                    tokens_after: Some(tokens_after),
                    by_user,
                });
            }
        }
    }

    fn apply_usage(session: &mut SessionHandle, usage: &TokenUsage, is_chatgpt_plan: bool) {
        session.meta.input_tokens += usage.input_tokens;
        session.meta.cached_tokens += usage.cached_tokens;
        session.meta.output_tokens += usage.output_tokens;

        if is_chatgpt_plan {
            // ChatGPT Plus/Pro plan calls carry no per-token API bill
            return;
        }

        if let Some(direct) = usage.direct_cost_usd.filter(|d| {
            *d >= 0.
                && d.is_finite()
                && !(usage.is_byok && session.config.pricing_per_token.is_some())
        }) {
            session.meta.cost_usd += direct;
        } else if usage.input_tokens == 0 && usage.output_tokens == 0 {
            session.meta.cost_known = false;
        } else if let Some(rates) = lookup_pricing(&session.config, usage.input_tokens) {
            let uncached = usage
                .input_tokens
                .saturating_sub(usage.cached_tokens)
                .saturating_sub(usage.cache_write_tokens);
            let turn_cost = (uncached as f64) * rates.input
                + (usage.cached_tokens as f64) * rates.cached_input
                + (usage.cache_write_tokens as f64) * rates.cache_write
                + (usage.output_tokens as f64) * rates.output;
            session.meta.cost_usd += turn_cost;
        } else {
            session.meta.cost_known = false;
        }
    }

    pub fn format_status_line(&self) -> String {
        let m = &self.session.meta;
        let used = fmt_commas(m.last_context_tokens);
        let window = match self.session.config.context_window {
            Some(w) if w > 0 => format!(" / {}", fmt_commas(w)),
            _ => String::new(),
        };
        let cost = if m.cost_known {
            format!(" | ${:.2}", m.cost_usd)
        } else {
            String::new()
        };
        let now = crate::session::now_unix();
        let elapsed_min = ((now - m.t0).max(0.0)) / 60.0;
        format!(
            "[harness] turn {} | context {used}{window} tokens | total in {} (cached {}) out {}{cost} | {elapsed_min:.1} min elapsed",
            m.turn,
            fmt_commas(m.input_tokens),
            fmt_commas(m.cached_tokens),
            fmt_commas(m.output_tokens),
        )
    }
}

pub fn fmt_commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn derive_title(text: &str) -> String {
    let first_line = text
        .lines()
        .map(|l| l.trim())
        .find(|l| !l.is_empty())
        .unwrap_or("New conversation");
    if first_line.chars().count() > 64 {
        let head: String = first_line.chars().take(64).collect();
        format!("{head}…")
    } else {
        first_line.to_string()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn retry_is_journaled_before_the_worker_starts() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        fs::write(dir.join("config.json"), r#"{"workdir":"/"}"#)?;
        let mut session = SessionHandle::load_dir(dir)?;
        let mut transcript = TranscriptManager::load_or_init(dir)?;
        transcript.push_user_message(&session.config.provider, "one", &[]);
        transcript.save_user_turn()?;
        session.meta.status = "idle".into();
        let marker = Agent::retry_marker(&session, &transcript.transcript_sha, "current", None)?;
        session.meta.extra.insert("failed_request".into(), marker);
        session.save_meta()?;

        let journal = dir.join("log/journal.jsonl");
        fs::create_dir_all(&journal)?;
        assert!(Agent::prepare_retry(dir, "current").is_err());
        fs::remove_dir(&journal)?;
        assert!(Agent::prepare_retry(dir, "stale").is_err());
        assert!(!journal.exists());

        let _admitted = Agent::prepare_retry(dir, "current")?;
        let event: Value = serde_json::from_slice(&fs::read(journal)?)?;
        assert_eq!(event["kind"], "turn_resume");
        assert_eq!(event["turn"], session.meta.turn);
        Ok(())
    }

    #[test]
    fn cancelled_tools_and_unread_steers_survive_turn_end() {
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("config.json"), r#"{"workdir":"/"}"#).unwrap();
        let mut agent = Agent::new(SessionHandle::load_dir(dir.path()).unwrap()).unwrap();
        let tx = agent.attach_steer_channel();
        tx.send("one".into()).unwrap();
        tx.send("two".into()).unwrap();
        assert_eq!(agent.take_pending_steers(), ["one", "two"]);
        assert!(tx.send("after".into()).is_err());
        assert!(agent.take_pending_steers().is_empty());

        agent.close_cancelled_calls(&[ToolCallRequest {
            call_id: "id".into(),
            name: "bash".into(),
            arguments: "{}".into(),
        }]);
        agent.transcript.save(true).unwrap();
        let saved = TranscriptManager::load_or_init(dir.path()).unwrap();
        assert_eq!(saved.items[0]["type"], "function_call_output");
        assert_eq!(saved.items[0]["call_id"], "id");
    }
}
