use super::*;
use crate::agent::Agent;
use crate::session::{CreateSessionOpts, SessionHandle};
use crate::tests::{env_lock, read_full_http_request};
use tokio::io::AsyncWriteExt;
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;

#[test]
fn estimates_only_new_content_and_discounts_images_and_opaque_fields() {
    let mut cfg = SessionConfig::default();
    let tools = json!([{"name":"bash"}]);
    let size = RequestSize::new(&cfg, "text", &tools);
    let mut items = vec![json!({"content":"ёжик", "signature":"x".repeat(8000)})];
    let saved = json!({"request":size.request,"tokens":345,"count":1,"prefix":fingerprint(&items)});
    items.push(json!({"type":"input_image","image_url":"x".repeat(9000)}));
    assert_eq!(size.estimate(&items, Some(&saved)), 1545);
    assert_eq!(size.estimate(&items, None), 1203);
    cfg.model = "other".into();
    assert_eq!(
        RequestSize::new(&cfg, "text", &tools).estimate(&items, Some(&saved)),
        1203
    );
    items[0]["content"] = json!("edit");
    assert_eq!(size.estimate(&items, Some(&saved)), 1203);
    assert_eq!(size.estimate(&[], Some(&saved)), 2);
}

#[test]
fn stale_reasoning_is_removed_only_from_the_compacted_copy() {
    let kept = vec![
        json!({"type":"reasoning", "encrypted_content":"old"}),
        json!({"type":"function_call", "name":"bash", "call_id":"id"}),
        json!({"type":"function_call_output", "call_id":"id", "output":"ok"}),
    ];
    for provider in ["openai-responses", "azure"] {
        let out = build_compacted_transcript_items(provider, "summary", &kept);
        assert_eq!(out[1..], kept[1..]);
        crate::transcript::validate_tool_pairs(&out).unwrap();
    }
    assert_eq!(kept[0]["encrypted_content"], "old");
    let thinking = json!({"type":"thinking", "signature":"old"});
    let text = json!({"type":"text","text":"ok"});
    let items = vec![
        json!({"role":"assistant","content":[thinking]}),
        json!({"role":"assistant","content":[thinking, text]}),
    ];
    let out = build_compacted_transcript_items("anthropic", "summary", &items);
    assert_eq!(out.len(), 2);
    assert_eq!(out[1]["content"], json!([text]));
    assert_eq!(items[1]["content"][0], thinking);
}
// A real local Responses transport, with no credential or external network access.
async fn scripted_agent(
    tmp: &Path,
    script: &[&'static str],
) -> Result<(Agent, tokio::task::JoinHandle<Vec<Value>>)> {
    std::env::set_var("FREEHAND_HOME", tmp.join("profile"));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}/v1", listener.local_addr()?);
    let script = script.to_owned();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for reply in script {
            let (mut socket, _) = listener.accept().await.unwrap();
            let raw = read_full_http_request(&mut socket).await;
            requests.push(serde_json::from_str(raw.split_once("\r\n\r\n").unwrap().1).unwrap());
            let (status, kind, body) = match reply {
                "overflow" => (
                    400,
                    "application/json",
                    json!({"error":{"code":"context_length_exceeded"}}).to_string(),
                ),
                "reject" => (
                    422,
                    "application/json",
                    json!({"error":{"param":"input"}}).to_string(),
                ),
                _ => {
                    let text = if reply == "oversized" {
                        "X".repeat(15000)
                    } else {
                        reply.into()
                    };
                    let msg =
                        json!({"role":"assistant","type":"message","content":[{"text":text}]});
                    let mut event =
                        json!({"type":"response.completed","response":{"output":[msg]}});
                    if reply == "measured" {
                        event["response"]["usage"] =
                            json!({"input_tokens":120566,"output_tokens":1});
                    }
                    (200, "text/event-stream", format!("data: {event}\n\n"))
                }
            };
            let response = format!(
                "HTTP/1.1 {status} test\r\nContent-Type: {kind}\r\n\
                Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            socket.write_all(response.as_bytes()).await.unwrap();
        }
        requests
    });
    let session = SessionHandle::create(CreateSessionOpts {
        cwd: Some(tmp.to_owned()),
        provider: Some("openai-responses".into()),
        model: Some("gpt-4.1".into()),
        api_base: Some(base),
        no_project: true,
        ..Default::default()
    })?;
    let mut agent = Agent::new(session)?;
    agent.session.config.compaction = Some(json!({"keep_recent_tokens":50}));
    agent
        .session
        .config
        .extra
        .insert("handoff_items".into(), json!(2));
    agent.session.save_config()?;
    agent.transcript.items = vec![
        json!({"role":"user","content":"original".repeat(120)}),
        json!({"role":"assistant","content":"older"}),
        json!({"role":"user","content":"latest".repeat(50)}),
    ];
    agent.transcript.save(true)?;
    Ok((agent, server))
}

#[tokio::test]
async fn oversized_overflow_summary_is_not_committed_or_billed_again_after_restart() -> Result<()> {
    let _guard = env_lock().lock().await;
    let tmp = tempfile::tempdir()?;
    let (mut agent, server) =
        scripted_agent(tmp.path(), &["overflow", "oversized", "overflow"]).await?;
    let path = agent.session.dir.join("transcript.json");
    let before = fs::read(&path)?;
    let result = agent.run_turn(None, None, CancellationToken::new()).await?;
    assert_eq!(result.status, "error");
    assert_eq!(fs::read(&path)?, before);
    assert_eq!(agent.session.meta.transcript_edits, 0);
    assert!(agent.session.meta.extra["rejected_compaction"].is_string());
    let id = agent.session.meta.extra["failed_request"]["id"]
        .as_str()
        .unwrap();
    let mut agent = Agent::prepare_retry(&agent.session.dir, id)?;
    let retry = agent.run_turn(None, None, CancellationToken::new()).await?;
    assert_eq!(retry.status, "error");
    assert!(agent
        .compact_now(None, CancellationToken::new())
        .await?
        .is_none());
    assert_eq!(fs::read(path)?, before);
    let requests = tokio::time::timeout(std::time::Duration::from_secs(3), server).await??;
    assert!(requests[1]["tools"].is_null());
    assert_eq!(requests[0]["input"], requests[2]["input"]);
    Ok(())
}

#[tokio::test]
async fn rejected_checkpoint_restores_unsummarized_history_with_steering_and_blocks_repeat(
) -> Result<()> {
    let _guard = env_lock().lock().await;
    for (reject, edit) in [("reject", false), ("overflow", true)] {
        let tmp = tempfile::tempdir()?;
        let (mut agent, server) =
            scripted_agent(tmp.path(), &["summary", reject, "updated"]).await?;
        if edit {
            agent.transcript.items[0]["content"] = json!("edited".repeat(160));
            agent.transcript.edited_pending = true;
            agent.transcript.save(false)?;
        }
        let original = agent.transcript.items.clone();
        let result = agent
            .compact_now(None, CancellationToken::new())
            .await?
            .unwrap();
        assert!(result.tokens_after < result.tokens_before);
        assert_eq!(agent.session.config.extra["handoff_items"], 0);
        let reload = || Agent::new(SessionHandle::load_dir(&agent.session.dir)?);
        let mut resumed = reload()?;
        resumed
            .attach_steer_channel()
            .send("late message".into())
            .unwrap();
        let result = resumed
            .run_turn(None, None, CancellationToken::new())
            .await?;
        assert_eq!(result.status, "error");
        assert!(result.final_reply.contains("Restored"));
        let mut restored = reload()?;
        assert_eq!(restored.session.config.extra["handoff_items"], 2);
        assert_eq!(restored.transcript.edited_pending, edit);
        assert_eq!(restored.transcript.items[..original.len()], original);
        assert_eq!(restored.transcript.items.len(), original.len() + 1);
        assert_eq!(
            restored.transcript.items.last().unwrap()["content"][0]["text"],
            "late message"
        );
        assert!(restored
            .compact_now(None, CancellationToken::new())
            .await?
            .is_none());
        // A genuine change to the part being summarized must not be blocked.
        restored.transcript.items[1]["content"] = json!("changed");
        restored.transcript.save(true)?;
        assert!(restored
            .compact_now(None, CancellationToken::new())
            .await?
            .is_some());
        let requests = tokio::time::timeout(std::time::Duration::from_secs(3), server).await??;
        assert!(requests[0]["tools"].is_null() && requests[2]["tools"].is_null());
        assert_eq!(
            requests[1]["input"][2]["content"][0]["text"],
            "late message"
        );
    }
    Ok(())
}

#[tokio::test]
async fn enabling_threshold_after_restart_uses_only_the_measured_prefix() -> Result<()> {
    let _guard = env_lock().lock().await;
    for edit in [false, true] {
        let tmp = tempfile::tempdir()?;
        let replies: &[&str] = if edit {
            &["measured", "done"]
        } else {
            &["measured", "summary", "done"]
        };
        let (mut agent, server) = scripted_agent(tmp.path(), replies).await?;
        agent.session.config.compaction = None;
        agent.session.save_config()?;
        let result = agent.run_turn(None, None, CancellationToken::new()).await?;
        assert_eq!(result.status, "replied");
        let mut next = Agent::new(SessionHandle::load_dir(&agent.session.dir)?)?;
        assert_eq!(next.session.meta.last_context_tokens, 120566);
        next.session.config.compaction = Some(json!({
            "enabled":true, "threshold_tokens":80000, "keep_recent_tokens":1
        }));
        next.session.save_config()?;
        if edit {
            next.transcript.items[1]["content"] = json!("other");
            next.transcript.save(true)?;
        }
        let user = crate::agent::UserTurnInput {
            text: "verify".into(),
            image_data_urls: vec![],
        };
        let result = next
            .run_turn(Some(user), None, CancellationToken::new())
            .await?;
        assert_eq!(result.final_reply, "done");
        // Missing usage must not carry a previous measurement over a different request.
        assert!(!next.session.meta.extra.contains_key("compaction_usage"));
        let requests = tokio::time::timeout(std::time::Duration::from_secs(3), server).await??;
        assert!(requests[0]["tools"].is_array());
        assert_eq!(requests[1]["tools"].is_null(), !edit);
        assert!(requests.last().unwrap()["tools"].is_array());
    }
    Ok(())
}

#[test]
fn borrowed_checkpoint_keeps_the_same_prompt_and_provider_messages() -> Result<()> {
    let tmp = tempfile::tempdir()?;
    let mut tm = TranscriptManager::load_or_init(tmp.path())?;
    let items = [
        json!({"role":"user", "content":[{"type":"input_text","text":"Проверка"}]}),
        json!({"type":"function_call", "name":"bash", "call_id":"a", "arguments":"{}"}),
        json!({"type":"function_call_output", "call_id":"a", "output":"ok"}),
        json!({"role":"assistant", "content":"done"}),
        json!({"role":"user", "content":"next"}),
    ];
    let plan = prepare_compaction(&items, 1, false).unwrap();
    assert!(std::ptr::eq(plan.history, &items[..4]));
    assert!(std::ptr::eq(plan.kept, &items[4..]));
    let text = build_summary_prompt(plan.history, "earlier", false);
    assert_eq!(
        text,
        format!(
            "<conversation>\n[User]: Проверка\n\n[Assistant tool call]: bash({{}})\n\n\
        [Tool result]: ok\n\n[Assistant]: done\n</conversation>\n\n\
        <previous-summary>\nearlier\n</previous-summary>\n\n{COMPACTION_FORMAT}"
        )
    );
    for provider in [
        "openai-responses",
        "openai-chat",
        "azure",
        "anthropic",
        "bedrock",
        "vertex-claude",
    ] {
        tm.push_user_message(provider, &text, &[]);
        assert_eq!(
            tm.items.pop().unwrap(),
            crate::transcript::text_message(provider, text.clone())
        );
    }
    Ok(())
}
