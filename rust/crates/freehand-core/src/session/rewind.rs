use super::*;
use crate::snapshots::{RewindCodeOutcome, SnapshotManager};
use crate::transcript::{
    canonical_sha, extract_item_text, parse_transcript_bytes, validate_tool_pairs,
    TranscriptManager,
};

pub struct RewindResult {
    pub text: String,
    pub items: usize,
    pub code: Option<RewindCodeOutcome>,
}

fn prefix_matches(items: &[Value], count: usize, sha: &str) -> bool {
    items
        .get(..count)
        .is_some_and(|prefix| canonical_sha(prefix) == sha)
}

// Archive paths in journal lines may name a different machine (or the parent of a fork).
// Never follow a path supplied in session metadata, and only accept the exact saved prefix.
fn archive_prefix(dir: &Path, count: usize, sha: &str) -> Option<Vec<Value>> {
    let outputs = dir.join("log/outputs");
    if !fs::symlink_metadata(&outputs).ok()?.is_dir() {
        return None;
    }
    let mut files = fs::read_dir(outputs)
        .ok()?
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_str()?;
            (name.starts_with("compaction-")
                && name.ends_with(".json")
                && entry.file_type().ok()?.is_file())
            .then(|| entry.path())
        })
        .collect::<Vec<_>>();
    files.sort_unstable();
    for path in files.into_iter().rev() {
        let Ok(raw) = fs::read(path) else { continue };
        let Ok(mut items) = parse_transcript_bytes(&raw) else {
            continue;
        };
        if prefix_matches(&items, count, sha) {
            items.truncate(count);
            return Some(items);
        }
    }
    None
}

fn restore_prefix(
    session: &SessionHandle,
    tm: &mut TranscriptManager,
    messages: &[MessageTurnIndex],
) -> Result<()> {
    let target = messages.last().context("No recorded messages")?;
    let count = target.items;
    let missing =
        "Cannot verify this conversation boundary after context changes. Nothing was rewound.";
    if let Some(sha) = &target.through_sha {
        let through = count.checked_add(1).context(missing)?;
        if !prefix_matches(&tm.items, through, sha) {
            tm.items = archive_prefix(&session.dir, through, sha).context(missing)?;
        }
    } else if count > 0 {
        // Old indexes have no fingerprint. Never guess a shifted position from a text fragment.
        anyhow::ensure!(
            !tm.edited_pending && session.meta.transcript_edits == 0,
            missing
        );
        for (i, message) in messages.iter().enumerate() {
            let item = tm.items.get(message.items).context(missing)?;
            let text = extract_item_text(item);
            let prompt = text
                .strip_prefix("<context>")
                .and_then(|t| t.split_once("</context>"))
                .map_or(text.as_str(), |(_, body)| body.trim_start());
            anyhow::ensure!(
                item["role"] == "user"
                    && prompt == message.text
                    && !prompt.is_empty()
                    && (i == 0 || message.items > messages[i - 1].items),
                missing
            );
        }
    }
    tm.items.truncate(count);
    validate_tool_pairs(&tm.items)?;
    tm.edited_pending = false;
    Ok(())
}

impl SessionHandle {
    pub fn rewind_conversation(&mut self, n: usize) -> Result<(String, usize)> {
        let outcome = self.rewind_to(n, true, false, false)?;
        Ok((outcome.text, outcome.items))
    }

    pub fn rewind_to(
        &mut self,
        n: usize,
        conversation: bool,
        code: bool,
        force: bool,
    ) -> Result<RewindResult> {
        let _guard = lock_session(&self.dir)?;
        self.refresh_locked()?;
        let mut messages = self.try_messages_index()?;
        let target = messages
            .get(n)
            .context("There is no such message to go back to.")?
            .clone();
        let snapshots = SnapshotManager::new(Path::new(&self.config.workdir), &self.dir, &self.id);
        let restore_files = || -> Result<Option<RewindCodeOutcome>> {
            if !code {
                return Ok(None);
            }
            let commit = target
                .commit
                .as_deref()
                .context("No saved file checkpoint for this message.")?;
            snapshots.rewind_locked(commit, force).map(Some)
        };
        if !conversation {
            return Ok(RewindResult {
                text: String::new(),
                items: 0,
                code: restore_files()?,
            });
        }
        let mut tm = TranscriptManager::load_or_init(&self.dir)?;
        restore_prefix(self, &mut tm, &messages[..=n])?;
        let checkpoint = checkpoint::Checkpoint::begin(&self.dir)?;
        tm.save(true)?;
        messages.truncate(n);
        write_atomic_0600(
            &self.dir.join("messages.json"),
            &serde_json::to_vec_pretty(&messages)?,
        )?;
        let mut next = self.clone();
        next.meta.last_context_tokens = if tm.items.is_empty() {
            0
        } else {
            tm.estimated_tokens()
        };
        for key in ["pending_compaction", "compaction_usage", "failed_request"] {
            next.meta.extra.remove(key);
        }
        if next.config.extra.contains_key("handoff_items") {
            next.config
                .extra
                .insert("handoff_items".into(), json!(tm.items.len()));
            next.save_config()?;
        }
        next.save_meta()?;
        let code = restore_files()?;
        checkpoint.commit(self, "rewind", json!({"users": n, "items": tm.items.len()}))?;
        *self = next;
        Ok(RewindResult {
            text: target.text,
            items: tm.items.len(),
            code,
        })
    }
}
