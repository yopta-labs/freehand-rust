//! The session lock decides whether the reply belongs to a waiting call or the durable
//! message queue. Never wait for the user or acquire the worker lock while holding it.
use super::{ControllerInner, QueuedMessage, SessionController};
use crate::selection::{self, Selection};
use anyhow::{ensure, Context, Result};
use freehand_core::questions::{Host, Question, Request, Response};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::sync::oneshot;

pub(super) struct Group {
    id: String,
    questions: Vec<Question>,
    waiting: Option<oneshot::Sender<Value>>,
    scope: String,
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

impl SessionController {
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
            g.admit(msg)?;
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
