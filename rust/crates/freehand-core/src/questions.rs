//! Interactive hosts opt in explicitly. A background request has exactly one tool result;
//! any later answer is user input, never another output for the original call ID.
use anyhow::{ensure, Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

pub const NAME: &str = "request_user_input";

pub fn spec() -> Value {
    json!({
        "type":"function", "name":NAME, "strict":false,
        "description":concat!(
            "Ask only about a missing fact or preference that materially affects the result and cannot be ",
            "discovered by inspecting the project. Do not ask for routine confirmation. Group 1–3 short, ",
            "self-contained questions in the user's language. Each allows one choice or free text. ",
            "By default you get a request_id: keep working on independent steps; replies arrive as user messages. ",
            "Use wait=true when blocked. To wait later, send only request_id and wait=true. ",
            "Use append=true only for a separate, new group while other questions are pending."
        ),
        "parameters":{
            "type":"object", "additionalProperties":false,
            "properties":{
                "wait":{"type":"boolean", "description":"Wait for the answer now. Default false."},
                "request_id":{"type":"string", "description":"Only to wait on an earlier request."},
                "append":{"type":"boolean"},
                "questions":{"type":"array", "minItems":1, "maxItems":3, "items":{
                    "type":"object", "required":["title"], "additionalProperties":false,
                    "properties":{
                        "title":{"type":"string", "description":"One clear question on a single line."},
                        "options":{"type":"array", "maxItems":6, "items":{"type":"string"},
                            "description":"Concise alternatives. Omit for free text. Do not add an Other option."}
                    }
                }}
            }
        }
    })
}

#[derive(Serialize, Deserialize, Debug)]
#[serde(deny_unknown_fields)]
pub struct Question {
    pub title: String,
    #[serde(default)]
    pub options: Vec<String>,
}

#[derive(Deserialize, Debug)]
#[serde(untagged, deny_unknown_fields)]
pub enum Request {
    New {
        questions: Vec<Question>,
        #[serde(default)]
        wait: bool,
        #[serde(default)]
        append: bool,
    },
    Resume {
        request_id: String,
        wait: bool,
    },
}

impl Request {
    fn parse(args: &Value) -> Result<Self> {
        let request: Self = serde_json::from_value(args.clone())
            .context("Provide questions or only request_id with wait=true")?;
        match &request {
            Self::Resume { request_id, wait } => {
                ensure!(
                    *wait && !request_id.trim().is_empty() && request_id.len() <= 64,
                    "To wait, send only request_id and wait=true"
                );
            }
            Self::New { questions, .. } => {
                ensure!(
                    (1..=3).contains(&questions.len()),
                    "Provide 1 to 3 questions"
                );
                for (i, q) in questions.iter().enumerate() {
                    ensure!(
                        !questions[..i]
                            .iter()
                            .any(|other| other.title.trim() == q.title.trim()),
                        "Use a distinct title for each question"
                    );
                    ensure!(q.options.len() <= 6, "Provide at most 6 options");
                    for s in std::iter::once(&q.title).chain(&q.options) {
                        ensure!(
                            !s.trim().is_empty()
                                && s.chars().count() <= 500
                                && !s.contains(['\u{2028}', '\u{2029}'])
                                && !s.contains(char::is_control),
                            "Use nonempty single-line titles and options of at most 500 characters"
                        );
                    }
                }
            }
        }
        Ok(request)
    }
}

pub enum Response {
    Receipt(Value),
    Wait(oneshot::Receiver<Value>),
}

pub trait Host: Send + Sync {
    fn ask(&self, request: Request) -> Result<Response>;
}

pub(crate) async fn execute(
    host: &dyn Host,
    args: &Value,
    cancel: &CancellationToken,
) -> (String, bool, String) {
    let answer = match Request::parse(args).and_then(|request| host.ask(request)) {
        Ok(Response::Receipt(value)) => value,
        Ok(Response::Wait(reply)) => tokio::select! {
            biased;
            result = reply => result.unwrap_or_else(|_| json!({"status":"stopped"})),
            _ = cancel.cancelled() => json!({"status":"stopped"}),
        },
        Err(e) => return (e.to_string(), false, "invalid question".into()),
    };
    let status = answer["status"].as_str().unwrap_or("unknown");
    (answer.to_string(), status != "stopped", status.into())
}

/// What readers see instead of tool JSON. Keep search and exports independent of transport IDs.
pub fn summary(args: &Value, output: &str) -> String {
    let Ok(receipt) = serde_json::from_str::<Value>(output) else {
        return output.to_owned();
    };
    if let Some(pairs) = receipt["answers"].as_array() {
        return pairs
            .iter()
            .filter_map(|pair| {
                Some(format!(
                    "{} → {}",
                    pair["question"].as_str()?,
                    pair["answer"].as_str()?
                ))
            })
            .collect::<Vec<_>>()
            .join("\n");
    }
    if let Some(items) = args["questions"].as_array() {
        return items
            .iter()
            .filter_map(|q| q["title"].as_str())
            .collect::<Vec<_>>()
            .join("\n");
    }
    receipt["status"].as_str().unwrap_or(output).to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_before_showing_any_part_of_a_request() {
        let one = json!({"title":"Question?"});
        for args in [
            json!({}),
            json!({"questions":[]}),
            json!({"questions":[one,one,one,one]}),
            json!({"questions":[one,one]}),
            json!({"questions":[one],"wait":1}),
            json!({"request_id":"a","wait":false}),
            json!({"request_id":"a","wait":true,"questions":[one]}),
            json!({"request_id":"a","wait":true,"append":false}),
            json!({"questions":[{"title":"bad\nline"}]}),
            json!({"questions":[{"title":"x".repeat(501)}]}),
            json!({"questions":[one,{"title":"ok","options":[" "]}]}),
            json!({"questions":[{"title":"ok","options":vec!["z";7]}]}),
        ] {
            assert!(Request::parse(&args).is_err(), "{args}");
        }
        assert!(Request::parse(&json!({"questions":[one]})).is_ok());
        assert!(Request::parse(&json!({"request_id":"a","wait":true})).is_ok());
    }
}
