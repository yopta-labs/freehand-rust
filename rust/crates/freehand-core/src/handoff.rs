//! Translate only pre-switch history, never provider-private signatures or reasoning.
//! Keep the native transcript, message offsets and rollback snapshots intact on disk.
use crate::transcript::{parse_data_url, tool_result, validate_tool_pairs};
use anyhow::{bail, ensure, Context, Result};
use serde_json::{json, Value};
use std::borrow::Cow;

pub(crate) fn for_connection<'a>(
    provider: &str,
    items: Cow<'a, [Value]>,
    prefix: usize,
) -> Result<Cow<'a, [Value]>> {
    if prefix == 0 {
        return Ok(items);
    }
    let (past, native) = items.split_at(prefix.min(items.len()));
    validate_tool_pairs(past)?;
    let mut out = Vec::with_capacity(items.len());
    let responses = matches!(provider, "openai-responses" | "azure");
    let anthropic = matches!(
        provider,
        "anthropic" | "bedrock" | "azure-claude" | "vertex-claude"
    );
    for item in past {
        let kind = item["type"].as_str().unwrap_or_default();
        if kind == "reasoning" {
            continue;
        }
        if kind == "function_call_output" || item["role"] == "tool" {
            let (id, output) = if kind == "function_call_output" {
                (&item["call_id"], &item["output"])
            } else {
                (&item["tool_call_id"], &item["content"])
            };
            out.push(tool_result(
                provider,
                id.as_str().context("Missing tool id")?,
                output
                    .as_str()
                    .context("Unsupported tool output during connection change")?,
            ));
            continue;
        }
        let role = if kind == "function_call" {
            "assistant"
        } else {
            item["role"]
                .as_str()
                .context("Cannot transfer this history item")?
        };
        let mut blocks = Vec::new();
        let mut calls = Vec::new();
        if kind == "function_call" {
            calls.push((&item["call_id"], &item["name"], item["arguments"].clone()));
        }
        if let Some(tcs) = item["tool_calls"].as_array() {
            for call in tcs {
                calls.push((
                    &call["id"],
                    &call["function"]["name"],
                    call["function"]["arguments"].clone(),
                ));
            }
        }
        let mut text = String::new();
        if let Some(s) = item["content"].as_str() {
            text.push_str(s);
        }
        for b in item["content"].as_array().into_iter().flatten() {
            match b["type"].as_str().unwrap_or("") {
                "thinking" | "redacted_thinking" => {}
                "input_text" | "output_text" | "text" => {
                    text.push_str(b["text"].as_str().unwrap_or_default())
                }
                "refusal" => text.push_str(b["refusal"].as_str().unwrap_or_default()),
                "tool_use" => calls.push((&b["id"], &b["name"], json!(b["input"].to_string()))),
                "tool_result" => out.push(tool_result(
                    provider,
                    b["tool_use_id"].as_str().context("Missing tool id")?,
                    b["content"]
                        .as_str()
                        .context("Unsupported tool output during connection change")?,
                )),
                "image" | "input_image" | "image_url" => {
                    let url = if b["source"]["type"] == "base64" {
                        format!(
                            "data:{};base64,{}",
                            b["source"]["media_type"]
                                .as_str()
                                .context("Missing image format")?,
                            b["source"]["data"].as_str().context("Missing image data")?
                        )
                    } else {
                        b["image_url"]
                            .as_str()
                            .or_else(|| b["image_url"]["url"].as_str())
                            .or_else(|| b["source"]["url"].as_str())
                            .context("Missing image URL")?
                            .to_owned()
                    };
                    ensure!(!url.starts_with("freehand-image:"), "Missing image data");
                    blocks.push(if responses {
                        json!({"type":"input_image","image_url":url})
                    } else if anthropic {
                        let source = if let Some((mime, data)) = parse_data_url(&url) {
                            json!({"type":"base64","media_type":mime,"data":data})
                        } else {
                            json!({"type":"url","url":url})
                        };
                        json!({"type":"image","source":source})
                    } else {
                        json!({"type":"image_url","image_url":{"url":url}})
                    });
                }
                _ => bail!("Unsupported history block during connection change"),
            }
        }
        let role = if !responses && matches!(role, "developer" | "system") {
            "user"
        } else {
            role
        };
        if !text.is_empty() || !blocks.is_empty() {
            if !text.is_empty() {
                let kind = if !responses {
                    "text"
                } else if role == "assistant" {
                    "output_text"
                } else {
                    "input_text"
                };
                blocks.insert(0, json!({"type":kind,"text":text}));
            }
            let mut msg = json!({"role":role});
            if responses {
                msg["type"] = json!("message");
            }
            msg["content"] =
                if !responses && !anthropic && blocks.len() == 1 && blocks[0]["type"] == "text" {
                    json!(text)
                } else {
                    Value::Array(blocks)
                };
            out.push(msg);
        }
        for (id, name, args) in calls {
            ensure!(
                id.is_string() && name.is_string() && args.is_string(),
                "Malformed historical tool call"
            );
            if responses {
                out.push(json!({"type":"function_call","call_id":id,"name":name,"arguments":args}));
            } else if anthropic {
                let input: Value = serde_json::from_str(args.as_str().unwrap())
                    .context("Invalid historical tool arguments")?;
                out.push(json!({"role":"assistant","content":[{"type":"tool_use","id":id,"name":name,"input":input}]}));
            } else {
                // A batch of Responses calls must become one assistant message followed by all outputs.
                if out.last().is_none_or(|v| v["role"] != "assistant") {
                    out.push(json!({"role":"assistant","content":""}));
                }
                let msg = out.last_mut().unwrap();
                if msg["tool_calls"].is_null() {
                    msg["tool_calls"] = json!([]);
                }
                msg["tool_calls"]
                    .as_array_mut()
                    .unwrap()
                    .push(json!({"type":"function","id":id,
                    "function":{"name":name,"arguments":args}}));
            }
        }
    }
    validate_tool_pairs(&out)?;
    out.extend_from_slice(native);
    Ok(Cow::Owned(out))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn handoff_preserves_images_and_batches_but_not_private_fields() -> Result<()> {
        let items = vec![
            json!({"role":"user","content":[{"type":"input_text","text":"hi"},
            {"type":"input_image","image_url":"data:image/png;base64,abc"}]}),
            json!({"type":"reasoning","encrypted_content":"private"}),
            json!({"type":"function_call","call_id":"a","name":"bash","arguments":"{}"}),
            json!({"type":"function_call","call_id":"b","name":"bash","arguments":"{}"}),
            tool_result("openai-responses", "a", "first"),
            tool_result("openai-responses", "b", "second"),
        ];
        let mut chat =
            for_connection("openai-chat", Cow::Borrowed(&items), items.len())?.into_owned();
        assert_eq!(chat[1]["tool_calls"].as_array().unwrap().len(), 2);
        assert_eq!(chat[2]["tool_call_id"], "a");
        assert!(!json!(chat).to_string().contains("private"));
        chat[1]["reasoning_content"] = json!("private");
        let mut anth = for_connection("anthropic", Cow::Borrowed(&chat), chat.len())?.into_owned();
        assert_eq!(anth[0]["content"][1]["source"]["data"], "abc");
        assert!(!json!(anth).to_string().contains("private"));
        anth.push(
            json!({"role":"assistant","content":[{"type":"thinking","signature":"private"}]}),
        );
        anth.push(json!({"type":"reasoning","encrypted_content":"native"}));
        let back = for_connection("openai-responses", Cow::Borrowed(&anth), anth.len() - 1)?;
        assert_eq!(back[0]["content"], items[0]["content"]);
        assert_eq!(back[1..5], items[2..6]);
        assert_eq!(back[5], anth[6]);
        assert!(for_connection("anthropic", Cow::Borrowed(&items), 4).is_err());
        Ok(())
    }
}
