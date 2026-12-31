//! The session lock decides whether the reply belongs to a waiting call or the durable
//! message queue. Never wait for the user or acquire the worker lock while holding it.
use super::{ControllerInner, QueuedMessage, SessionController};
use crate::selection::{self, Selection};
use anyhow::{ensure, Context, Result};
use freehand_core::questions::{Host, Question, Request, Response};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use uuid::Uuid;

pub(super) struct Group {
    id: String,
    questions: Vec<Question>,
    waiting: Option<oneshot::Sender<Value>>,
    scope: String,
    drafts: HashMap<Uuid, (u64, bool)>,
}

impl ControllerInner {
    pub(super) fn question_snapshot(&self) -> Vec<Value> {
        self.questions
            .iter()
            .map(|g| {
                json!({
                    "id":g.id, "questions":g.questions, "wait":g.waiting.is_some()
                })
            })
            .collect()
    }

    pub(super) fn finish_questions(&mut self) {
        self.questions.retain(|group| {
            group.waiting.is_some() || group.drafts.values().any(|(_, active)| *active)
        });
    }

    pub(crate) fn clear_questions(&mut self) {
        self.questions.clear();
    }
}

impl Host for SessionController {
    fn ask(&self, request: Request) -> Result<Response> {
        let mut g = self.inner.lock().unwrap();
        ensure!(g.busy && !g.stopping, "Turn stopped");
        let (index, wait) = match request {
            Request::Resume { request_id, .. } => {
                let Some(i) = g.questions.iter().position(|q| q.id == request_id) else {
                    return Ok(Response::Receipt(
                        json!({"status":"not_pending","request_id":request_id,
                        "message":"Check for a reply with this ID. Do not infer an answer."}),
                    ));
                };
                (i, true)
            }
            Request::New {
                questions,
                wait,
                append,
            } => {
                let duplicate = g
                    .questions
                    .iter()
                    .flat_map(|group| &group.questions)
                    .any(|old| questions.iter().any(|q| q.title.trim() == old.title.trim()));
                if !g.questions.is_empty() && (!append || duplicate || g.questions.len() >= 3) {
                    return Ok(Response::Receipt(json!({"status":"already_pending",
                        "pending":g.questions.iter().map(|q| &q.id).collect::<Vec<_>>(),
                        "message":"Wait with request_id and wait=true. At most three independent groups."})));
                }
                let scope = selection::scope(&g.session.config);
                g.questions.push(Group {
                    id: uuid::Uuid::new_v4().simple().to_string(),
                    questions,
                    waiting: None,
                    drafts: HashMap::new(),
                    scope,
                });
                (g.questions.len() - 1, wait)
            }
        };
        let group = &mut g.questions[index];
        let response = if wait {
            ensure!(group.waiting.is_none(), "Already waiting");
            let (tx, rx) = oneshot::channel();
            group.waiting = Some(tx);
            Response::Wait(rx)
        } else {
            Response::Receipt(json!({"status":"pending","request_id":group.id}))
        };
        self.questions_changed(&mut g);
        Ok(response)
    }
}

pub(super) struct DraftPoll {
    check: String,
    replies: mpsc::Sender<Uuid>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct DraftReport {
    client: String,
    revision: u64,
    ids: Vec<String>,
    check: Option<String>,
}

impl SessionController {
    // Draft contents stay in the window. Keep separate revisions so a slow request, an empty
    // second window or a chat switch cannot discard another window's unfinished answers.
    pub(crate) fn question_drafts(&self, body: Value) -> Result<()> {
        let report: DraftReport = serde_json::from_value(body)?;
        let client = Uuid::parse_str(&report.client)?;
        ensure!(report.ids.len() <= 3, "Invalid question groups");
        let mut g = self.inner.lock().unwrap();
        if report.check.is_some()
            && g.draft_poll.as_ref().map(|p| &p.check) != report.check.as_ref()
        {
            return Ok(());
        }
        for group in &mut g.questions {
            if group.drafts.len() >= 64 && !group.drafts.contains_key(&client) {
                continue;
            }
            let state = group.drafts.entry(client).or_default();
            if report.revision > state.0 {
                *state = (report.revision, report.ids.contains(&group.id));
            }
        }
        if let Some(poll) = &g.draft_poll {
            if report.check.is_some() {
                let _ = poll.replies.try_send(client);
            }
        }
        Ok(())
    }

    // Sample open windows after the model finishes: a final keystroke can race a separate HTTP
    // request. Never replay a poll or let a suspended tab indefinitely delay a queued task.
    pub(super) async fn check_question_drafts(&self) {
        let (tx, mut rx) = mpsc::channel(64);
        let count = {
            let mut g = self.inner.lock().unwrap();
            if g.questions.is_empty() || g.stopping || self.broadcast_tx.receiver_count() == 0 {
                return;
            }
            let check = Uuid::new_v4().simple().to_string();
            let event = super::SequencedEvent {
                seq: 0,
                payload: json!({"type":"question_drafts", "check":check}),
            };
            g.draft_poll = Some(DraftPoll { check, replies: tx });
            self.broadcast_tx.send(event).unwrap_or_default()
        };
        let _ = tokio::time::timeout(std::time::Duration::from_millis(500), async {
            let mut seen = HashSet::new();
            while seen.len() < count {
                let Some(client) = rx.recv().await else {
                    break;
                };
                seen.insert(client);
            }
        })
        .await;
        self.inner.lock().unwrap().draft_poll = None;
    }

    pub(super) fn questions_changed(&self, g: &mut ControllerInner) {
        let snapshot = g.question_snapshot();
        self.emit_locked(g, json!({"type":"questions","questions":snapshot}));
    }

    pub(crate) fn answer(self: &Arc<Self>, id: &str, body: &Value) -> Result<()> {
        let mut g = self.inner.lock().unwrap();
        ensure!(!g.stopping, "Turn stopped");
        let index = g
            .questions
            .iter()
            .position(|q| q.id == id)
            .context("This question is no longer pending.")?;
        let group = &g.questions[index];
        let skip = body["skip"] == true;
        ensure!(
            body.as_object().is_some_and(|o| o.len() == 1),
            "Expected answers or skip=true"
        );
        let mut result = json!({"status":"skipped","request_id":id});
        let mut text = format!("Reply to {id}:");
        if skip {
            text.push_str("\nSkipped.");
        } else {
            let answers = body["answers"]
                .as_array()
                .context("Provide an array of answers")?;
            ensure!(
                answers.len() == group.questions.len(),
                "Answer every question"
            );
            let mut pairs = Vec::new();
            for (answer, q) in answers.iter().zip(&group.questions) {
                let answer = answer.as_str().unwrap_or_default().trim();
                ensure!(
                    !answer.is_empty() && answer.chars().count() <= 4000,
                    "Each answer must be between 1 and 4000 characters"
                );
                pairs.push(json!({"question":q.title,"answer":answer}));
                text.push_str(&format!("\n{}\n{answer}", q.title));
            }
            result["status"] = json!("answered");
            result["answers"] = Value::Array(pairs);
        }
        let busy = g.busy;
        let enqueue = group.waiting.is_none() && (busy || !skip);
        if enqueue {
            let target = if busy {
                &g.session.config
            } else {
                g.pending.as_ref().unwrap_or(&g.session.config)
            };
            ensure!(
                group.scope == selection::scope(target),
                "Connection changed. Review the destination before sending."
            );
            let msg = QueuedMessage::answer(text, Selection::new(target));
            // Keep the form and answers on screen if the outbox write fails.
            g.check_outbox()?;
            g.admit(msg, None)?;
        }
        let group = g.questions.remove(index);
        self.questions_changed(&mut g);
        if let Some(tx) = group.waiting {
            ensure!(tx.send(result).is_ok(), "Turn already stopped");
        }
        drop(g);
        if enqueue {
            self.dispatch(busy);
        }
        Ok(())
    }
}
