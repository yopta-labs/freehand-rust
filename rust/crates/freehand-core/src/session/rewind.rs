use super::*;
use crate::attachments::{TurnUploads, MAX_IMAGE_BYTES};
use crate::snapshots::{RewindCodeOutcome, SnapshotManager};
use crate::transcript::{
    canonical_sha, extract_item_text, parse_transcript_bytes, validate_tool_pairs,
    TranscriptManager,
};
use sha2::{Digest, Sha256};

pub struct RewindResult {
    pub text: String,
    pub items: usize,
    pub code: Option<RewindCodeOutcome>,
    pub pictures: Vec<String>,
    pub missing_pictures: bool,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct RewindConfirmation {
    history: String,
    plan: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct RewindPreview {
    pub confirmation: RewindConfirmation,
    pub files: Vec<crate::snapshots::RewindFilePreview>,
    pub off: Option<String>,
    pub operation: Option<String>,
    pub text: String,
}

fn history_revision(
    session: &SessionHandle,
    messages: &[MessageTurnIndex],
    n: usize,
) -> Result<(String, TurnUploads)> {
    let mut uploads = crate::attachments::turn_uploads(&session.dir, n)?;
    uploads
        .pictures
        .retain(|p| p.read(&session.dir, MAX_IMAGE_BYTES as u64).is_some());
    let mut hash = Sha256::new();
    serde_json::to_writer(&mut hash, &(&session.id, n, messages, &uploads))?;
    // Old journals don't have operation UUIDs. Include the append-only history too, so
    // replacing a turn with identical text and context cannot reuse its confirmation.
    for path in ["log/journal.jsonl", "transcript.json"] {
        let mut file = fs::File::open(session.dir.join(path))?;
        hash.update(file.metadata()?.len().to_le_bytes());
        std::io::copy(&mut file, &mut hash)?;
    }
    Ok((hex::encode(hash.finalize()), uploads))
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
    pub fn rewind_preview(&self, n: usize, files_off: Option<String>) -> Result<RewindPreview> {
        let _guard = self.clone().lock_current()?;
        let messages = self.try_messages_index()?;
        let target = messages
            .get(n)
            .context("There is no such message to go back to.")?;
        let (history, uploads) = history_revision(self, &messages, n)?;
        let snapshots = SnapshotManager::new(Path::new(&self.config.workdir), &self.dir, &self.id);
        let mut preview = RewindPreview {
            confirmation: RewindConfirmation {
                history,
                plan: None,
            },
            operation: uploads.operation,
            text: target.text.clone(),
            files: Vec::new(),
            off: files_off.or_else(|| snapshots.disabled_reason.clone()),
        };
        if preview.off.is_none() {
            if let Some(commit) = target.commit.as_deref() {
                match snapshots.preview_locked(Some(commit)) {
                    Ok(plan) => {
                        preview.confirmation.plan = Some(plan.revision);
                        preview.files = plan.files;
                    }
                    Err(e) => preview.off = Some(e.to_string()),
                }
            } else {
                preview.off = Some("No saved file checkpoint for this message.".into());
            }
        }
        Ok(preview)
    }

    /// Keep the session locked until the client has recorded the outcome in the transcript.
    pub fn undo_confirmed(
        &mut self,
        revision: &str,
        paths: Option<&[String]>,
    ) -> Result<(crate::snapshots::UndoOutcome, SessionGuard)> {
        let guard = self.lock_current()?;
        let snapshots = SnapshotManager::new(Path::new(&self.config.workdir), &self.dir, &self.id);
        let outcome = snapshots.undo_locked(false, paths, Some(revision))?;
        Ok((outcome, guard))
    }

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
        self.rewind(n, conversation, code, force, None)
    }

    pub fn rewind_confirmed(
        &mut self,
        n: usize,
        conversation: bool,
        code: bool,
        force: bool,
        expected: &RewindConfirmation,
    ) -> Result<RewindResult> {
        self.rewind(n, conversation, code, force, Some(expected))
    }

    fn rewind(
        &mut self,
        n: usize,
        conversation: bool,
        code: bool,
        force: bool,
        expected: Option<&RewindConfirmation>,
    ) -> Result<RewindResult> {
        let _guard = self.lock_current()?;
        let mut messages = self.try_messages_index()?;
        let target = messages
            .get(n)
            .context("There is no such message to go back to.")?
            .clone();
        let snapshots = SnapshotManager::new(Path::new(&self.config.workdir), &self.dir, &self.id);
        let uploads = if let Some(expected) = expected {
            let (history, uploads) = history_revision(self, &messages, n)?;
            anyhow::ensure!(
                history == expected.history,
                "The conversation changed. Reload this chat and review the changes again."
            );
            uploads
        } else {
            TurnUploads::default()
        };
        let plan = if code {
            let commit = target
                .commit
                .as_deref()
                .context("No saved file checkpoint for this message.")?;
            let revision = expected
                .map(|e| {
                    e.plan
                        .as_deref()
                        .context("Review file changes before restoring.")
                })
                .transpose()?;
            Some(snapshots.plan_locked(Some(commit), None, revision)?)
        } else {
            None
        };
        if !conversation {
            return Ok(RewindResult {
                text: String::new(),
                items: 0,
                pictures: Vec::new(),
                missing_pictures: false,
                code: plan
                    .map(|p| snapshots.apply_files(p, force, false))
                    .transpose()?,
            });
        }
        let mut tm = TranscriptManager::load_or_init(&self.dir)?;
        restore_prefix(self, &mut tm, &messages[..=n])?;
        let mut checkpoint = checkpoint::Checkpoint::begin(&self.dir)?;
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
        let code = if let Some(plan) = plan {
            match snapshots.restore_steps(plan, force, false, &mut checkpoint) {
                Ok(outcome) => Some(outcome),
                Err(e) => return Err(checkpoint.abort(e)),
            }
        } else {
            None
        };
        checkpoint.commit(self, "rewind", json!({"users": n, "items": tm.items.len()}))?;
        *self = next;
        Ok(RewindResult {
            missing_pictures: uploads.pictures.len() != uploads.count,
            pictures: uploads.pictures.into_iter().map(|p| p.name).collect(),
            text: target.text,
            items: tm.items.len(),
            code,
        })
    }
}
