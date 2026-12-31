use crate::compaction::item_calls_and_results;
use crate::config::write_atomic_0600;
use anyhow::{anyhow, Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub enum TranscriptEditOutcome {
    Unchanged,
    Invalid {
        error: String,
    },
    Adopted {
        before_items: usize,
        after_items: usize,
        tail_items: usize,
        tokens_before: u64,
        tokens_after: u64,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContextItemInfo {
    pub kind: String,
    pub chars: usize,
    pub preview: String,
    pub images: usize,
    pub tokens: u64,
}

#[derive(Debug, Clone)]
pub struct TranscriptManager {
    pub session_dir: PathBuf,
    pub items: Vec<Value>,
    pub transcript_sha: String,
    pub saved_len: usize,
    pub edited_pending: bool,
    canonical_len: usize,
    last_edit_pair: Option<(Vec<Value>, Vec<Value>)>,
}

impl TranscriptManager {
    pub fn transcript_path(session_dir: &Path) -> PathBuf {
        session_dir.join("transcript.json")
    }

    pub fn last_good_path(session_dir: &Path) -> PathBuf {
        session_dir.join(".state").join("transcript.last_good.json")
    }

    pub fn load_or_init(session_dir: &Path) -> Result<Self> {
        let t_path = Self::transcript_path(session_dir);
        let lg_path = Self::last_good_path(session_dir);
        fs::create_dir_all(session_dir.join(".state"))?;

        let (items, sha, restore) = match fs::read(&t_path) {
            Ok(raw) => match parse_transcript_bytes(&raw) {
                Ok(items) => (items, sha256_hex(&raw), false),
                Err(err) => {
                    let backup = fs::read(&lg_path)
                        .context(err)
                        .context("invalid transcript and no readable backup")?;
                    let items = parse_transcript_bytes(&backup)
                        .context("invalid transcript and backup; both files have been preserved")?;
                    (items, String::new(), true)
                }
            },
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
                let items = match fs::read(&lg_path) {
                    Ok(raw) => parse_transcript_bytes(&raw).context("invalid transcript backup")?,
                    Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
                    Err(err) => return Err(err.into()),
                };
                (items, String::new(), true)
            }
            Err(err) => return Err(err.into()),
        };
        // An external edit (or a saved compaction) may outlive the process that made it.
        let edited_pending =
            !restore && fs::read(&lg_path).is_ok_and(|raw| sha256_hex(&raw) != sha);
        let mut mgr = Self {
            session_dir: session_dir.to_path_buf(),
            saved_len: items.len(),
            items,
            transcript_sha: sha,
            edited_pending,
            canonical_len: 0,
            last_edit_pair: None,
        };
        if restore {
            mgr.save(true)?;
        }
        Ok(mgr)
    }

    pub fn save(&mut self, good: bool) -> Result<()> {
        self.capture_local_images();
        let bytes = transcript_bytes(&self.items)?;
        let sha = sha256_hex(&bytes);
        let unchanged = self.transcript_sha == sha;
        let path = Self::transcript_path(&self.session_dir);
        if !unchanged || !matches_snapshot(&path, &bytes) {
            write_atomic_0600(&path, &bytes)?;
        }
        self.canonical_len = bytes.len();
        self.transcript_sha = sha;
        self.saved_len = self.items.len();

        if good && !self.edited_pending {
            let backup = Self::last_good_path(&self.session_dir);
            if !unchanged || !matches_snapshot(&backup, &bytes) {
                write_atomic_0600(&backup, &bytes)?;
            }
        }
        Ok(())
    }

    /// Reuse the digest from save/save_append only for a complete canonical snapshot.
    /// A retry can instead start from foreign JSON or an unsaved recovery note.
    pub(crate) fn checkpoint_sha(&self) -> String {
        if self.canonical_len != 0 && self.saved_len == self.items.len() {
            self.transcript_sha.clone()
        } else {
            canonical_sha(&self.items)
        }
    }

    /// Only for callers that appended to the saved prefix. Rewrites (edits, rewind,
    /// compaction) always use save(), as does the first save of a foreign JSON file.
    pub(crate) fn save_append(&mut self, good: bool) -> Result<()> {
        if self.canonical_len < 64 * 1024
            || self.saved_len == 0
            || self.items.len() <= self.saved_len
        {
            return self.save(good);
        }
        let path = Self::transcript_path(&self.session_dir);
        let prefix = self.canonical_len - JSON_END.len();
        let (mut next, hash) =
            append_base(&path, prefix, &self.transcript_sha, clone_snapshot(&path))?;
        self.capture_images_from(self.saved_len);
        let delta = transcript_bytes(&self.items[self.saved_len..])?;
        let suffix = delta
            .strip_prefix(JSON_START)
            .context("unexpected transcript envelope")?;
        next.write_all(b",")?;
        next.write_all(suffix)?;
        next.flush()?;
        // Prepare both private files before publishing either. An editor may replace the public
        // path immediately, and an out-of-space error while copying must leave both snapshots intact.
        let backup = Self::last_good_path(&self.session_dir);
        let snapshot = if good && !self.edited_pending {
            Some(backup_snapshot(&mut next, &backup)?)
        } else {
            None
        };
        next.persist(&path)?;
        self.transcript_sha = hex::encode(hash.chain_update(b",").chain_update(suffix).finalize());
        self.canonical_len = prefix + 1 + suffix.len();
        self.saved_len = self.items.len();
        if let Some(snapshot) = snapshot {
            snapshot.persist(backup)?;
        }
        Ok(())
    }

    /// Detects if the model (via `bash`) or user (via `/context`) edited `transcript.json` on disk.
    /// Preserves any `tail` items added during the current turn after `self.saved_len`.
    pub fn load_if_edited(&mut self) -> TranscriptEditOutcome {
        let t_path = Self::transcript_path(&self.session_dir);
        let Ok(raw) = fs::read(&t_path) else {
            return TranscriptEditOutcome::Unchanged;
        };
        let disk_sha = sha256_hex(&raw);
        if disk_sha == self.transcript_sha {
            return TranscriptEditOutcome::Unchanged;
        }

        self.adopt_edit(&raw).unwrap_or_else(|error| {
            self.canonical_len = 0;
            self.transcript_sha = disk_sha;
            TranscriptEditOutcome::Invalid {
                error: error.to_string(),
            }
        })
    }

    fn adopt_edit(&mut self, raw: &[u8]) -> Result<TranscriptEditOutcome> {
        let mut edited = parse_transcript_bytes(raw)?;
        let before_items = self.saved_len.min(self.items.len());
        let (before, tail) = self.items.split_at(before_items);
        let after_items = edited.len();
        let tokens_before = estimate_items_tokens(before);
        let tokens_after = estimate_items_tokens(&edited);
        let after = edited.clone();

        // The editing command can remove its own call. Keep the actual invocation with its
        // live result; never restore arbitrary older calls deliberately removed by an edit.
        if !tail.is_empty() {
            let live: HashSet<_> = tail
                .iter()
                .flat_map(|i| item_calls_and_results(i).1)
                .collect();
            let kept: HashSet<_> = edited
                .iter()
                .flat_map(|i| item_calls_and_results(i).0)
                .collect();
            for item in before {
                let (calls, _) = item_calls_and_results(item);
                if calls
                    .iter()
                    .any(|id| live.contains(id) && !kept.contains(id))
                {
                    edited.push(item.clone());
                }
            }
            edited.extend_from_slice(tail);
        }
        validate_tool_pairs(&edited)?;
        let tail_items = edited.len() - after_items;
        if !self.edited_pending
            && (!tail.is_empty() || !Self::last_good_path(&self.session_dir).exists())
        {
            // Rollback must include commands already executed, not just the pre-execution snapshot.
            self.write_rollback(&self.items)?;
        }
        let previous = std::mem::replace(&mut self.items, edited);
        let pending = self.edited_pending;
        self.edited_pending = true;
        if let Err(error) = self.save(false) {
            self.items = previous;
            self.edited_pending = pending;
            return Err(error);
        }
        let mut previous = previous;
        previous.truncate(before_items);
        self.last_edit_pair = Some((previous, after));
        Ok(TranscriptEditOutcome::Adopted {
            before_items,
            after_items,
            tail_items,
            tokens_before,
            tokens_after,
        })
    }

    fn write_rollback(&self, items: &[Value]) -> Result<()> {
        validate_tool_pairs(items)?;
        write_atomic_0600(
            &Self::last_good_path(&self.session_dir),
            &transcript_bytes(items)?,
        )
    }

    /// A user message sent after an edit belongs to both histories until the API accepts one.
    pub(crate) fn save_user_turn(&mut self) -> Result<()> {
        if self.edited_pending {
            self.capture_local_images();
            let mut rollback =
                parse_transcript_bytes(&fs::read(Self::last_good_path(&self.session_dir))?)?;
            rollback.extend_from_slice(&self.items[self.saved_len..]);
            self.write_rollback(&rollback)?;
        }
        self.save_append(true)
    }

    // 0.0.5 could save the invocation only in last_good and the result only in
    // transcript.json. Reunite an unambiguous pair without discarding either history.
    fn recover_split_responses(
        &mut self,
        mut backup: Vec<Value>,
        pending: &[(usize, String)],
    ) -> Result<usize> {
        let mut insertions = Vec::new();
        for (index, id) in pending {
            let call = &backup[*index];
            anyhow::ensure!(
                call["type"] == "function_call",
                "incomplete tool batch in backup"
            );
            let mut matching = self
                .items
                .iter()
                .enumerate()
                .filter(|(_, item)| item["call_id"] == *id);
            let Some((mut position, mut output)) = matching.next() else {
                anyhow::bail!("missing tool result in both transcripts");
            };
            if output == call {
                (position, output) = matching
                    .next()
                    .context("missing tool result in both transcripts")?;
            } else {
                insertions.push((position, call.clone()));
            }
            anyhow::ensure!(
                output["type"] == "function_call_output" && matching.next().is_none(),
                "ambiguous tool result in edited transcript at item #{position}"
            );
            backup.push(output.clone());
        }
        let mut repaired = self.items.clone();
        insertions.sort_by_key(|(index, _)| *index);
        for (position, call) in insertions.into_iter().rev() {
            repaired.insert(position, call);
        }
        validate_tool_pairs(&repaired)?;
        self.write_rollback(&backup)?;
        self.items = repaired;
        self.save(false)?;
        Ok(pending.len())
    }

    /// Recover a tool batch interrupted before its outputs reached transcript.json. Only use
    /// journal entries from this exact turn; unknown execution state must never trigger replay.
    pub(crate) fn repair_tool_pairs(&mut self, provider: &str, turn: u64) -> Result<usize> {
        let mut interrupted = !self.edited_pending;
        if self.edited_pending {
            let backup =
                parse_transcript_bytes(&fs::read(Self::last_good_path(&self.session_dir))?)?;
            interrupted = self.items.starts_with(&backup);
            if !interrupted && matches!(provider, "openai-responses" | "azure") {
                let pending = missing_outputs(&backup)?;
                if !pending.is_empty() {
                    return self.recover_split_responses(backup, &pending);
                }
            }
        }
        let missing = missing_outputs(&self.items)?;
        if missing.is_empty() {
            return Ok(0);
        }
        let mut outputs = HashMap::new();
        let journal = self.session_dir.join("log/journal.jsonl");
        if let Ok(file) = fs::File::open(journal) {
            use std::io::{BufRead, BufReader};
            for line in BufReader::new(file).lines().map_while(Result::ok) {
                let Ok(entry) = serde_json::from_str::<Value>(&line) else {
                    continue;
                };
                if entry["kind"] == "tool_call" && entry["turn"] == turn {
                    if let Some(id) = entry["call_id"].as_str() {
                        outputs.remove(id);
                    }
                }
                if entry["kind"] == "tool" && entry["turn"] == turn {
                    if let (Some(id), Some(text)) =
                        (entry["call_id"].as_str(), entry["output"].as_str())
                    {
                        outputs.insert(id.to_owned(), text.to_owned());
                    }
                }
            }
        }
        for (index, id) in missing.iter().rev() {
            let text = outputs
                .get(id)
                .map(String::as_str)
                .unwrap_or("[interrupted before a result was saved; execution status unknown]");
            self.items
                .insert(index + 1, tool_result(provider, id, text));
        }
        validate_tool_pairs(&self.items)?;
        if interrupted {
            self.edited_pending = false;
        }
        self.save(true)?;
        Ok(missing.len())
    }

    /// Takes the `(before_items, after_items)` pair captured by the most recent `load_if_edited()`, if any.
    pub fn take_last_edit_pair(&mut self) -> Option<(Vec<Value>, Vec<Value>)> {
        self.last_edit_pair.take()
    }

    /// Restores `.state/transcript.last_good.json` when an API provider rejects the model's edited transcript.
    pub fn revert_to_last_good(&mut self) -> Result<()> {
        let lg_path = Self::last_good_path(&self.session_dir);
        let raw = fs::read(&lg_path)?;
        let items = parse_transcript_bytes(&raw)?;
        validate_tool_pairs(&items)?;
        self.items = items;
        self.edited_pending = false;
        self.save(true)?;
        Ok(())
    }

    pub fn mark_call_accepted(&mut self) -> Result<()> {
        if self.edited_pending {
            self.edited_pending = false;
            self.save(true)?;
        }
        Ok(())
    }

    /// Freezes any local image file paths referenced in `transcript.json` into `<session_dir>/image-blobs/<sha256>`
    /// so subsequent working-tree edits or deletions never break conversation replay.
    fn capture_local_images(&mut self) {
        self.capture_images_from(0);
    }

    fn capture_images_from(&mut self, start: usize) {
        let mut workdir = None;
        for item in &mut self.items[start..] {
            if item["role"] == "user" {
                visit_images(&mut item["content"], &mut |url| {
                    if !is_local_path(url) {
                        return ImageAction::Keep;
                    }
                    let project = workdir.get_or_insert_with(|| image_workdir(&self.session_dir));
                    freeze_path(url, &self.session_dir, project)
                        .map_or(ImageAction::Keep, ImageAction::Replace)
                });
            }
        }
    }

    pub fn materialize_for_wire(&self) -> Cow<'_, [Value]> {
        self.wire_images(false).0
    }

    /// Local paths are valid in the editable transcript, never on the wire. Retry missing paths on
    /// each request so restoring the file fixes a saved chat without rewriting its history.
    pub(crate) fn wire_images(&self, inline_only: bool) -> (Cow<'_, [Value]>, usize) {
        let has_images = |item: &Value| {
            item["role"] == "user"
                && item["content"].as_array().is_some_and(|blocks| {
                    blocks.iter().any(|b| {
                        matches!(
                            b["type"].as_str(),
                            Some("input_image" | "image" | "image_url" | "tool_result")
                        )
                    })
                })
        };
        if !self.items.iter().any(has_images) {
            return (Cow::Borrowed(&self.items), 0);
        }
        let blobs = self.session_dir.join("image-blobs");
        let mut workdir = None;
        let mut skipped = 0;
        let mut items = self.items.clone();
        for item in &mut items {
            if item["role"] == "user" {
                let omitted = visit_images(&mut item["content"], &mut |url| {
                    if url.starts_with("data:") {
                        return if valid_inline_image(url) {
                            ImageAction::Keep
                        } else {
                            ImageAction::Skip
                        };
                    }
                    if url.starts_with("https://") || url.starts_with("http://") {
                        return if inline_only {
                            ImageAction::Skip
                        } else {
                            ImageAction::Keep
                        };
                    }
                    let frozen = if is_local_path(url) {
                        let project =
                            workdir.get_or_insert_with(|| image_workdir(&self.session_dir));
                        freeze_path(url, &self.session_dir, project)
                    } else {
                        None
                    };
                    let bytes = frozen
                        .as_deref()
                        .unwrap_or(url)
                        .strip_prefix("freehand-image:")
                        .and_then(|digest| verified_image_blob(&blobs, digest));
                    let Some(bytes) = bytes else {
                        return ImageAction::Skip;
                    };
                    let Some(mime) = image_mime(&bytes) else {
                        return ImageAction::Skip;
                    };
                    let data = base64::engine::general_purpose::STANDARD.encode(bytes);
                    ImageAction::Replace(format!("data:{mime};base64,{data}"))
                });
                if omitted > 0 && item["content"].as_array().is_some_and(Vec::is_empty) {
                    // Preserve offsets used by provider handoff without sending an empty block array.
                    item["content"] = Value::String(String::new());
                }
                skipped += omitted;
            }
        }
        (Cow::Owned(items), skipped)
    }

    pub fn push_user_message(&mut self, provider: &str, text: &str, image_data_urls: &[String]) {
        match provider {
            "openai-responses" | "azure" => {
                let mut content = vec![json!({ "type": "input_text", "text": text })];
                for url in image_data_urls {
                    content.push(json!({
                        "type": "input_image",
                        "image_url": url,
                        "detail": "auto"
                    }));
                }
                self.items.push(json!({
                    "type": "message",
                    "role": "user",
                    "content": content
                }));
            }
            "anthropic" | "bedrock" | "azure-claude" | "vertex-claude" => {
                let mut content = Vec::new();
                for url in image_data_urls {
                    if let Some((mime, b64)) = parse_data_url(url) {
                        content.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": mime,
                                "data": b64
                            }
                        }));
                    }
                }
                content.push(json!({ "type": "text", "text": text }));
                self.items.push(json!({
                    "role": "user",
                    "content": content
                }));
            }
            _ => {
                if image_data_urls.is_empty() {
                    self.items.push(json!({
                        "role": "user",
                        "content": text
                    }));
                } else {
                    let mut content = vec![json!({ "type": "text", "text": text })];
                    for url in image_data_urls {
                        content.push(json!({
                            "type": "image_url",
                            "image_url": { "url": url }
                        }));
                    }
                    self.items.push(json!({
                        "role": "user",
                        "content": content
                    }));
                }
            }
        }
    }

    pub fn push_harness_note(&mut self, provider: &str, note: &str) {
        match provider {
            "openai-responses" | "azure" => {
                self.items.push(json!({
                    "type": "message",
                    "role": "developer",
                    "content": [{ "type": "input_text", "text": note }]
                }));
            }
            "anthropic" | "bedrock" | "azure-claude" | "vertex-claude" => {
                self.items.push(json!({
                    "role": "user",
                    "content": [{ "type": "text", "text": note }]
                }));
            }
            _ => {
                self.items.push(json!({
                    "role": "user",
                    "content": note
                }));
            }
        }
    }

    pub fn push_tool_result(&mut self, provider: &str, call_id: &str, output: &str) {
        self.items.push(tool_result(provider, call_id, output));
    }

    pub fn summarize_context(&self) -> Vec<ContextItemInfo> {
        self.items.iter().map(classify_context_item).collect()
    }

    pub fn estimated_tokens(&self) -> u64 {
        estimate_items_tokens(&self.items)
    }
}

// A summary can be as large as the entire transcript. Move its text into the wire
// message rather than reopening the transcript just to construct a temporary turn.
pub(crate) fn text_message(provider: &str, text: String) -> Value {
    let mut message = json!({"role":"user"});
    let block = match provider {
        "openai-responses" | "azure" => {
            message["type"] = json!("message");
            "input_text"
        }
        "anthropic" | "bedrock" | "azure-claude" | "vertex-claude" => "text",
        _ => {
            message["content"] = Value::String(text);
            return message;
        }
    };
    message["content"] = json!([{"type":block}]);
    message["content"][0]["text"] = Value::String(text);
    message
}

pub(crate) fn tool_result(provider: &str, call_id: &str, output: &str) -> Value {
    match provider {
        "openai-responses" | "azure" => {
            json!({
                "type": "function_call_output",
                "call_id": call_id,
                "output": output
            })
        }
        "anthropic" | "bedrock" | "azure-claude" | "vertex-claude" => {
            json!({
                "role": "user",
                "content": [{
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "content": output
                }]
            })
        }
        _ => {
            json!({
                "role": "tool",
                "tool_call_id": call_id,
                "content": output
            })
        }
    }
}

fn missing_outputs(items: &[Value]) -> Result<Vec<(usize, String)>> {
    let mut pending = HashMap::new();
    for (index, item) in items.iter().enumerate() {
        let (calls, results) = item_calls_and_results(item);
        for id in calls {
            anyhow::ensure!(
                pending.insert(id, index).is_none(),
                "duplicate tool call at item #{index}"
            );
        }
        for id in results {
            anyhow::ensure!(
                pending.remove(&id).is_some(),
                "unmatched tool result at item #{index}"
            );
        }
    }
    let mut missing: Vec<_> = pending.into_iter().map(|(id, index)| (index, id)).collect();
    missing.sort_unstable();
    Ok(missing)
}

pub(crate) fn validate_tool_pairs(items: &[Value]) -> Result<()> {
    anyhow::ensure!(
        missing_outputs(items)?.is_empty(),
        "tool call without a result"
    );
    Ok(())
}

const JSON_START: &[u8] = b"{\n  \"items\": [";
const JSON_END: &[u8] = b"\n  ]\n}";

// On ext4/tmpfs, stream the saved prefix to a private file while verifying it. This avoids
// serializing the old JSON again or keeping a second, transcript-sized buffer in memory.
fn append_base(
    path: &Path,
    prefix: usize,
    expected: &str,
    cloned: Option<tempfile::NamedTempFile>,
) -> Result<(tempfile::NamedTempFile, Sha256)> {
    let mut hash = Sha256::new();
    let mut closing = [0; JSON_END.len()];
    let next = if let Some(mut next) = cloned {
        let file = next.as_file_mut();
        anyhow::ensure!(
            file.metadata()?.len() == (prefix + JSON_END.len()) as u64,
            "transcript size changed"
        );
        std::io::copy(&mut file.take(prefix as u64), &mut hash)?;
        file.read_exact(&mut closing)?;
        file.seek(SeekFrom::Start(prefix as u64))?;
        next
    } else {
        anyhow::ensure!(
            fs::symlink_metadata(path)?.is_file(),
            "transcript is not a regular file"
        );
        let mut source = fs::File::open(path)?;
        let mut next = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        let mut buffer = vec![0; 128 * 1024];
        let mut left = prefix;
        while left > 0 {
            let size = left.min(buffer.len());
            source.read_exact(&mut buffer[..size])?;
            hash.update(&buffer[..size]);
            next.write_all(&buffer[..size])?;
            left -= size;
        }
        source.read_exact(&mut closing)?;
        anyhow::ensure!(
            source.read(&mut buffer[..1])? == 0,
            "transcript grew during save"
        );
        next
    };
    anyhow::ensure!(
        closing == JSON_END
            && hex::encode(hash.clone().chain_update(closing).finalize()) == expected,
        "transcript changed during save; refusing to overwrite the edit"
    );
    Ok((next, hash))
}

fn backup_snapshot(
    next: &mut tempfile::NamedTempFile,
    backup: &Path,
) -> Result<tempfile::NamedTempFile> {
    if let Some(snapshot) = clone_snapshot(next.path()) {
        return Ok(snapshot);
    }
    let mut snapshot = tempfile::NamedTempFile::new_in(backup.parent().unwrap())?;
    let source = next.as_file_mut();
    source.rewind()?;
    let size = std::io::copy(source, snapshot.as_file_mut())?;
    anyhow::ensure!(
        size == source.metadata()?.len(),
        "incomplete transcript backup"
    );
    Ok(snapshot)
}

// A reflink is a private copy, never a hard link. Updating a JSON tail in place
// would expose a half-written file to both external editors and crash recovery.
fn clone_snapshot(path: &Path) -> Option<tempfile::NamedTempFile> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    let dest = tempfile::NamedTempFile::new_in(path.parent()?).ok()?;
    #[cfg(target_os = "linux")]
    {
        use std::os::fd::AsRawFd;
        let source = fs::File::open(path).ok()?;
        // SAFETY: FICLONE takes two live file descriptors, not pointers.
        let result = unsafe { libc::ioctl(dest.as_raw_fd(), libc::FICLONE, source.as_raw_fd()) };
        (result == 0).then_some(dest)
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::unix::fs::PermissionsExt;
        // std uses clonefile on APFS. Reopen because a clone replaces the inode.
        let tmp = dest.into_temp_path();
        fs::remove_file(&tmp).ok()?;
        fs::copy(path, &tmp).ok()?;
        let file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&tmp)
            .ok()?;
        file.set_permissions(fs::Permissions::from_mode(0o600))
            .ok()?;
        Some(tempfile::NamedTempFile::from_parts(file, tmp))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        drop(dest);
        None
    }
}

// Borrow the slice: json! would first copy the entire history into a new DOM.
#[derive(Serialize)]
struct Envelope<'a> {
    items: &'a [Value],
}

fn transcript_bytes(items: &[Value]) -> Result<Vec<u8>> {
    Ok(serde_json::to_vec_pretty(&Envelope { items })?)
}

pub(crate) fn canonical_sha(items: &[Value]) -> String {
    let mut hash = Sha256::new();
    serde_json::to_writer_pretty(&mut hash, &Envelope { items }).expect("JSON transcript");
    hex::encode(hash.finalize())
}

fn matches_snapshot(path: &Path, bytes: &[u8]) -> bool {
    // An editor can replace either file between saves, including with a symlink or a public file.
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    if !meta.is_file() || meta.len() != bytes.len() as u64 {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if meta.mode() & 0o777 != 0o600 || meta.nlink() != 1 {
            return false;
        }
    }
    fs::read(path).is_ok_and(|raw| raw == bytes)
}

pub fn parse_transcript_bytes(raw: &[u8]) -> Result<Vec<Value>> {
    let value: Value = serde_json::from_slice(raw)?;
    let array = match value {
        Value::Object(mut obj) => obj.remove("items").unwrap_or_default(),
        other => other,
    };
    let Value::Array(arr) = array else {
        return Err(anyhow!(
            "transcript.json must be an object {{\"items\": [...]}} or a JSON array"
        ));
    };
    for (idx, el) in arr.iter().enumerate() {
        if !el.is_object() {
            return Err(anyhow!("transcript item #{idx} must be a JSON object"));
        }
    }
    Ok(arr)
}

pub fn estimate_items_tokens(items: &[Value]) -> u64 {
    let bytes: usize = items
        .iter()
        .map(|v| serde_json::to_string(v).map(|s| s.len()).unwrap_or(0))
        .sum();
    ((bytes as u64) / 4).max(1)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hex::encode(hasher.finalize())
}

pub(crate) fn parse_data_url(url: &str) -> Option<(String, String)> {
    let rest = url.strip_prefix("data:")?;
    let (meta, data) = rest.split_once(";base64,")?;
    Some((meta.to_string(), data.to_string()))
}

pub(crate) fn image_mime(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some("image/jpeg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if bytes.starts_with(b"RIFF") && bytes.get(8..12) == Some(b"WEBP") {
        Some("image/webp")
    } else {
        None
    }
}

fn image_workdir(session: &Path) -> PathBuf {
    crate::session::read_optional_json::<Value>(&session.join("config.json"))
        .ok()
        .flatten()
        .and_then(|cfg| cfg["workdir"].as_str().map(PathBuf::from))
        .unwrap_or_else(|| session.to_path_buf())
}

fn valid_inline_image(url: &str) -> bool {
    let Some((mime, data)) = url
        .strip_prefix("data:")
        .and_then(|s| s.split_once(";base64,"))
    else {
        return false;
    };
    base64::engine::general_purpose::STANDARD
        .decode(data)
        .is_ok_and(|bytes| image_mime(&bytes) == Some(mime))
}

fn is_local_path(url: &str) -> bool {
    !["data:", "freehand-image:", "http://", "https://"]
        .iter()
        .any(|prefix| url.starts_with(prefix))
}

enum ImageAction {
    Keep,
    Replace(String),
    Skip,
}

fn visit_images(content: &mut Value, convert: &mut impl FnMut(&str) -> ImageAction) -> usize {
    let Some(blocks) = content.as_array_mut() else {
        return 0;
    };
    let mut skipped = 0;
    blocks.retain_mut(|block| {
        if block["type"] == "tool_result" {
            skipped += visit_images(&mut block["content"], convert);
            return true;
        }
        let input = block["type"] == "input_image";
        if input && block["file_id"].is_string() && block.get("image_url").is_none() {
            return true;
        }
        let source = match block["type"].as_str() {
            Some("input_image" | "image_url") => &mut block["image_url"],
            Some("image") if block["source"]["type"] == "url" => &mut block["source"],
            _ => return true,
        };
        let url = source
            .as_str()
            .or_else(|| source["url"].as_str())
            .unwrap_or_default();
        let new_url = match convert(url) {
            ImageAction::Keep => return true,
            ImageAction::Skip => {
                skipped += 1;
                return false;
            }
            ImageAction::Replace(url) => url,
        };
        if source.is_string() || input {
            *source = Value::String(new_url);
        } else if source["type"] == "url" && new_url.starts_with("data:") {
            if let Some((mime, data)) = parse_data_url(&new_url) {
                *source = json!({"type":"base64", "media_type":mime, "data":data});
            }
        } else {
            source["url"] = Value::String(new_url);
        }
        true
    });
    skipped
}

fn read_local_image(path: &Path) -> Option<Vec<u8>> {
    let meta = fs::symlink_metadata(path).ok()?;
    if !meta.is_file() || meta.len() > 20_000_000 {
        return None;
    }
    let bytes = fs::read(path).ok()?;
    image_mime(&bytes)?;
    Some(bytes)
}

pub(crate) fn verified_image_blob(dir: &Path, digest: &str) -> Option<Vec<u8>> {
    if digest.len() != 64
        || !digest.bytes().all(|b| b.is_ascii_hexdigit())
        || !fs::symlink_metadata(dir).ok()?.is_dir()
    {
        return None;
    }
    let bytes = read_local_image(&dir.join(digest))?;
    (sha256_hex(&bytes) == digest).then_some(bytes)
}

fn freeze_path(raw: &str, session: &Path, workdir: &Path) -> Option<String> {
    let path = if raw.starts_with("file:") {
        url::Url::parse(raw).ok()?.to_file_path().ok()?
    } else {
        workdir.join(raw)
    };
    let path = path.canonicalize().ok()?;
    let uploads = session.join("images");
    let mut allowed = vec![workdir.to_owned(), std::env::temp_dir()];
    #[cfg(unix)]
    allowed.push(PathBuf::from("/tmp"));
    if fs::symlink_metadata(&uploads).is_ok_and(|m| m.is_dir()) {
        allowed.push(uploads);
    }
    if !allowed
        .iter()
        .any(|root| root.canonicalize().is_ok_and(|p| path.starts_with(p)))
    {
        return None;
    }
    let bytes = read_local_image(&path)?;
    let digest = sha256_hex(&bytes);
    let blobs = session.join("image-blobs");
    fs::create_dir_all(&blobs).ok()?;
    if !fs::symlink_metadata(&blobs).ok()?.is_dir() {
        return None;
    }
    if verified_image_blob(&blobs, &digest).is_none() {
        write_atomic_0600(&blobs.join(&digest), &bytes).ok()?;
    }
    Some(format!("freehand-image:{digest}"))
}

fn classify_context_item(item: &Value) -> ContextItemInfo {
    let raw = serde_json::to_string(item).unwrap_or_default();
    let chars = raw.chars().count();
    let tokens = ((raw.len() as u64) / 4).max(1);
    let item_type = item.get("type").and_then(|t| t.as_str()).unwrap_or("");
    let role = item.get("role").and_then(|r| r.as_str()).unwrap_or("");

    let (kind, preview, images) = if item_type == "reasoning" {
        ("reasoning", "[reasoning]".to_string(), 0)
    } else if item_type == "function_call" {
        let args = item.get("arguments").and_then(|a| a.as_str()).unwrap_or("");
        ("call", format!("bash {args}"), 0)
    } else if item_type == "function_call_output" || role == "tool" {
        let out = item
            .get("output")
            .or_else(|| item.get("content"))
            .and_then(|o| o.as_str())
            .unwrap_or("");
        ("result", first_line_preview(out), 0)
    } else {
        let text = extract_item_text(item);
        let imgs = count_images_in_item(item);
        let k = if role == "developer" || role == "system" || text.starts_with("[harness]") {
            "note"
        } else if role == "assistant" {
            if item.get("tool_calls").is_some()
                || item
                    .get("content")
                    .and_then(|c| c.as_array())
                    .map(|a| {
                        a.iter()
                            .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_use"))
                    })
                    .unwrap_or(false)
            {
                "call"
            } else {
                "assistant"
            }
        } else if item
            .get("content")
            .and_then(|c| c.as_array())
            .map(|a| {
                a.iter()
                    .any(|b| b.get("type").and_then(|t| t.as_str()) == Some("tool_result"))
            })
            .unwrap_or(false)
        {
            "result"
        } else {
            "user"
        };
        (k, first_line_preview(&text), imgs)
    };

    ContextItemInfo {
        kind: kind.to_string(),
        chars,
        preview,
        images,
        tokens,
    }
}

pub fn extract_item_text(item: &Value) -> String {
    if let Some(s) = item.get("content").and_then(|c| c.as_str()) {
        return s.to_string();
    }
    if let Some(arr) = item.get("content").and_then(|c| c.as_array()) {
        let mut parts = Vec::new();
        for block in arr {
            if let Some(t) = block.get("text").and_then(|v| v.as_str()) {
                parts.push(t);
            } else if let Some(t) = block.get("content").and_then(|v| v.as_str()) {
                parts.push(t);
            }
        }
        return parts.join("\n");
    }
    String::new()
}

fn count_images_in_item(item: &Value) -> usize {
    let Some(arr) = item.get("content").and_then(|c| c.as_array()) else {
        return 0;
    };
    arr.iter()
        .filter(|b| {
            matches!(
                b.get("type").and_then(|t| t.as_str()),
                Some("input_image" | "image" | "image_url")
            )
        })
        .count()
}

fn first_line_preview(s: &str) -> String {
    let trimmed = s.trim();
    let line = trimmed.lines().next().unwrap_or("");
    if line.chars().count() > 140 {
        let head: String = line.chars().take(140).collect();
        format!("{head}…")
    } else {
        line.to_string()
    }
}

#[cfg(test)]
mod recovery_tests {
    use super::*;

    const RESPONSES: &str = "openai-responses";

    fn call(id: &str) -> Value {
        json!({"type":"function_call", "name":"bash", "call_id":id, "arguments":"{}"})
    }

    #[test]
    fn live_results_survive_compaction_restart_and_rejection() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut tm = TranscriptManager::load_or_init(dir.path())?;
        tm.push_user_message(RESPONSES, "original", &[]);
        tm.save(true)?;
        tm.items.extend([call("one"), call("two")]);
        tm.save(false)?;
        let path = TranscriptManager::transcript_path(dir.path());
        fs::write(&path, serde_json::to_vec(&json!([call("one")]))?)?;
        tm.push_tool_result(RESPONSES, "one", "first");
        tm.push_tool_result(RESPONSES, "two", "second");
        let original = tm.items.clone();
        assert!(matches!(
            tm.load_if_edited(),
            TranscriptEditOutcome::Adopted { .. }
        ));
        assert_eq!(tm.items, original[1..]);
        let mut resumed = TranscriptManager::load_or_init(dir.path())?;
        assert!(resumed.edited_pending);
        resumed.push_user_message(RESPONSES, "next", &[]);
        resumed.save_user_turn()?;
        resumed.revert_to_last_good()?;
        assert_eq!(&resumed.items[..5], original);
        assert_eq!(extract_item_text(&resumed.items[5]), "next");
        assert!(!TranscriptManager::load_or_init(dir.path())?.edited_pending);
        Ok(())
    }

    #[test]
    fn legacy_split_pair_keeps_both_histories_and_the_real_result() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut tm = TranscriptManager::load_or_init(dir.path())?;
        tm.push_user_message(RESPONSES, "original", &[]);
        tm.items.push(call("edit"));
        tm.save(true)?;
        tm.items.clear();
        tm.push_user_message(RESPONSES, "summary", &[]);
        tm.push_tool_result(RESPONSES, "edit", "completed");
        tm.save(false)?;
        let mut resumed = TranscriptManager::load_or_init(dir.path())?;
        assert_eq!(resumed.repair_tool_pairs(RESPONSES, 1)?, 1);
        assert_eq!(extract_item_text(&resumed.items[0]), "summary");
        assert_eq!(resumed.items[1], call("edit"));
        assert_eq!(resumed.items[2]["output"], "completed");
        resumed.revert_to_last_good()?;
        assert_eq!(extract_item_text(&resumed.items[0]), "original");
        assert_eq!(resumed.items[1], call("edit"));
        assert_eq!(resumed.items[2]["output"], "completed");
        Ok(())
    }

    #[test]
    fn ambiguous_legacy_result_preserves_both_files() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut tm = TranscriptManager::load_or_init(dir.path())?;
        tm.items.push(call("edit"));
        tm.save(true)?;
        tm.items.clear();
        tm.push_tool_result(RESPONSES, "edit", "first");
        tm.push_tool_result(RESPONSES, "edit", "second");
        tm.save(false)?;
        let files = || -> Result<_> {
            Ok((
                fs::read(TranscriptManager::transcript_path(dir.path()))?,
                fs::read(TranscriptManager::last_good_path(dir.path()))?,
            ))
        };
        let before = files()?;
        let mut resumed = TranscriptManager::load_or_init(dir.path())?;
        assert!(resumed.repair_tool_pairs(RESPONSES, 1).is_err());
        assert_eq!(files()?, before);
        Ok(())
    }

    #[test]
    fn invalid_edits_do_not_replace_valid_pairs() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut tm = TranscriptManager::load_or_init(dir.path())?;
        tm.items.push(call("a"));
        tm.push_tool_result(RESPONSES, "a", "ok");
        tm.save(true)?;
        let original = tm.items.clone();
        for invalid in [
            json!([original[0]]),
            json!([original[1]]),
            json!([original[1], original[0]]),
            json!([original[0], original[1], original[1]]),
        ] {
            fs::write(
                TranscriptManager::transcript_path(dir.path()),
                serde_json::to_vec(&invalid)?,
            )?;
            assert!(matches!(
                tm.load_if_edited(),
                TranscriptEditOutcome::Invalid { .. }
            ));
            assert_eq!(tm.items, original);
            assert!(!tm.edited_pending);
        }
        Ok(())
    }

    #[test]
    fn interrupted_batch_recovers_only_matching_journal_results_once() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut tm = TranscriptManager::load_or_init(dir.path())?;
        tm.items.extend([call("a"), call("b")]);
        tm.save(false)?;
        fs::create_dir(dir.path().join("log"))?;
        fs::write(
            dir.path().join("log/journal.jsonl"),
            concat!(
                "{\"kind\":\"tool\",\"turn\":3,\"call_id\":\"a\",\"output\":\"committed\"}\n",
                "{\"kind\":\"tool\",\"turn\":2,\"call_id\":\"b\",\"output\":\"wrong\"}\n",
                "{\"kind\":\"tool\",\"turn\":3,\"call_id\":\"b\",\"output\":\"stale\"}\n",
                "{\"kind\":\"tool_call\",\"turn\":3,\"call_id\":\"b\"}\n",
                "{\"kind\":\"to"
            ),
        )?;
        let mut resumed = TranscriptManager::load_or_init(dir.path())?;
        assert_eq!(resumed.repair_tool_pairs(RESPONSES, 3)?, 2);
        assert_eq!(resumed.items[1], tool_result(RESPONSES, "a", "committed"));
        assert!(resumed.items[3]["output"]
            .as_str()
            .unwrap()
            .contains("unknown"));
        assert!(!resumed.edited_pending);
        let mut again = TranscriptManager::load_or_init(dir.path())?;
        assert_eq!(again.repair_tool_pairs(RESPONSES, 3)?, 0);
        assert_eq!(again.items, resumed.items);
        Ok(())
    }

    #[test]
    fn interrupted_native_messages_keep_existing_outputs_and_following_user_text() -> Result<()> {
        for (provider, message) in [
            (
                "openai-chat",
                json!({"role":"assistant","tool_calls":[{"id":"a"},{"id":"b"}]}),
            ),
            (
                "anthropic",
                json!({"role":"assistant","content":[{"type":"tool_use","id":"a"},
                {"type":"tool_use","id":"b"}]}),
            ),
        ] {
            let dir = tempfile::tempdir()?;
            let mut tm = TranscriptManager::load_or_init(dir.path())?;
            tm.items.push(message);
            tm.push_tool_result(provider, "a", "kept");
            tm.push_user_message(provider, "continue", &[]);
            assert_eq!(tm.repair_tool_pairs(provider, 5)?, 1);
            assert_eq!(item_calls_and_results(&tm.items[1]).1, ["b"]);
            assert_eq!(tm.items[2], tool_result(provider, "a", "kept"));
            assert_eq!(extract_item_text(&tm.items[3]), "continue");
        }
        Ok(())
    }
}

#[cfg(test)]
mod storage_tests {
    use super::*;

    #[test]
    fn snapshot_bytes_keep_legacy_format_and_accept_both_envelopes() -> Result<()> {
        let items = vec![
            json!({"role":"user","content":"проверка"}),
            json!({"vendor":[1,null]}),
        ];
        let bytes = transcript_bytes(&items)?;
        assert_eq!(bytes, serde_json::to_vec_pretty(&json!({"items":items}))?);
        assert_eq!(parse_transcript_bytes(&bytes)?, items);
        assert_eq!(parse_transcript_bytes(&serde_json::to_vec(&items)?)?, items);
        assert!(parse_transcript_bytes(br#"{"items":{}}"#).is_err());
        assert!(parse_transcript_bytes(b"[1]").is_err());
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn repeated_saves_reuse_private_files_but_restore_changed_or_missing_snapshots() -> Result<()> {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = tempfile::tempdir()?;
        let mut tm = TranscriptManager::load_or_init(dir.path())?;
        let path = TranscriptManager::transcript_path(dir.path());
        let backup = TranscriptManager::last_good_path(dir.path());
        tm.push_user_message("openai-responses", "one", &[]);
        tm.save(false)?;
        assert_ne!(fs::read(&path)?, fs::read(&backup)?);
        tm.save(true)?;
        let primary = fs::File::open(&path)?;
        let copy = fs::File::open(&backup)?;
        assert_ne!(primary.metadata()?.ino(), copy.metadata()?.ino());
        tm.save(true)?;
        assert_eq!(primary.metadata()?.ino(), fs::metadata(&path)?.ino());
        assert_eq!(copy.metadata()?.ino(), fs::metadata(&backup)?.ino());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644))?;
        fs::remove_file(&backup)?;
        tm.save(true)?;
        assert_eq!(fs::metadata(&path)?.mode() & 0o777, 0o600);
        let expected = fs::read(&path)?;
        assert_eq!(fs::read(&backup)?, expected);
        fs::write(&path, vec![b' '; expected.len()])?;
        assert_eq!(fs::read(&backup)?, expected);
        tm.save(true)?;
        assert_eq!(fs::read(&path)?, expected);
        Ok(())
    }
}

#[cfg(test)]
mod incremental_tests {
    use super::*;

    #[test]
    fn append_matches_full_json_and_preserves_independent_rollback() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut tm = TranscriptManager::load_or_init(dir.path())?;
        tm.push_user_message("openai-responses", &"ю".repeat(50000), &[]);
        tm.save(true)?;
        let path = TranscriptManager::transcript_path(dir.path());
        let backup = TranscriptManager::last_good_path(dir.path());
        let base = fs::read(&path)?;
        assert!(matches!(tm.materialize_for_wire(), Cow::Borrowed(_)));
        tm.items
            .push(json!({"type":"function_call","call_id":"run"}));
        tm.save_append(false)?;
        assert_eq!(fs::read(&backup)?, base);
        tm.push_tool_result("openai-responses", "run", "one\ntwo");
        tm.push_user_message("openai-responses", "ещё", &[]);
        tm.save_append(true)?;
        let expected = transcript_bytes(&tm.items)?;
        assert_eq!(fs::read(&path)?, expected);
        assert_eq!(tm.transcript_sha, sha256_hex(&expected));
        assert_eq!(fs::read(&backup)?, expected);
        fs::write(&path, "[]")?;
        assert_eq!(fs::read(&backup)?, expected);
        assert!(matches!(
            tm.load_if_edited(),
            TranscriptEditOutcome::Adopted { .. }
        ));
        tm.revert_to_last_good()?;
        assert_eq!(fs::read(&path)?, expected);
        Ok(())
    }

    #[test]
    fn streamed_prefix_matches_snapshot_and_rejects_external_edits() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let path = dir.path().join("transcript.json");
        let original = transcript_bytes(&[json!({"role":"user", "content":"a".repeat(400000)})])?;
        let sha = sha256_hex(&original);
        let prefix = original.len() - JSON_END.len();
        fs::write(&path, &original)?;
        let (file, hash) = append_base(&path, prefix, &sha, None)?;
        assert_eq!(fs::read(file.path())?, original[..prefix]);
        assert_eq!(hex::encode(hash.chain_update(JSON_END).finalize()), sha);
        let mut edited = original.clone();
        edited[300000] = b'b';
        for bad in [
            &edited[..],
            &original[..prefix],
            &[&original[..], b" "].concat(),
        ] {
            fs::write(&path, bad)?;
            assert!(append_base(&path, prefix, &sha, None).is_err());
            assert_eq!(fs::read(&path)?, bad);
        }
        Ok(())
    }

    #[test]
    fn append_never_replaces_external_edit_or_backup_on_conflict() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let mut tm = TranscriptManager::load_or_init(dir.path())?;
        tm.push_user_message("openai-responses", &"a".repeat(100000), &[]);
        tm.save(true)?;
        let path = TranscriptManager::transcript_path(dir.path());
        let backup = TranscriptManager::last_good_path(dir.path());
        let original = fs::read(&path)?;
        let mut edited = original.clone();
        edited[90000] = b'b';
        fs::write(&path, &edited)?;
        tm.push_user_message("openai-responses", "next", &[]);
        assert!(tm.save_append(true).is_err());
        assert_eq!(tm.saved_len, 1);
        assert_eq!(fs::read(&path)?, edited);
        assert_eq!(fs::read(&backup)?, original);
        assert!(matches!(
            tm.load_if_edited(),
            TranscriptEditOutcome::Adopted { tail_items: 1, .. }
        ));
        assert_eq!(tm.items.len(), 2);
        Ok(())
    }

    #[test]
    #[ignore = "manual release benchmark with ~1M estimated tokens"]
    fn benchmark_million_token_session() -> Result<()> {
        for append in [false, true] {
            let dir = tempfile::tempdir()?;
            let mut tm = TranscriptManager::load_or_init(dir.path())?;
            for i in 0..1000 {
                tm.items.push(json!({"type":"function_call","call_id":i.to_string(),"name":"bash","arguments":"{}"}));
                tm.push_tool_result("openai-responses", &i.to_string(), &"x".repeat(4000));
            }
            tm.save(true)?;
            let path = TranscriptManager::transcript_path(dir.path());
            let cloned = clone_snapshot(&path).is_some();
            let tokens = tm.estimated_tokens();
            let now = std::time::Instant::now();
            for _ in 0..20 {
                tm.push_user_message("openai-responses", "next", &[]);
                if append {
                    tm.save_append(true)?;
                } else {
                    tm.save(true)?;
                }
            }
            eprintln!(
                "{tokens} estimated tokens, clone={cloned}, append={append}, 20 saves: {:?}",
                now.elapsed()
            );
            assert_eq!(fs::read(&path)?, transcript_bytes(&tm.items)?);

            let config = crate::config::SessionConfig::default();
            let prompt = crate::prompt::compose_session_prompt_file(true, true);
            let tools = json!([crate::bash::bash_tool_spec("bench", true)]);
            let sizing = || crate::compaction::RequestSize::new(&config, &prompt, &tools);
            let start = std::time::Instant::now();
            for _ in 0..1000 {
                std::hint::black_box(sizing().checkpoint(&tm, tokens));
            }
            let checkpoint = start.elapsed() / 1000;
            let size = sizing();
            let saved = size.checkpoint(&tm, tokens);
            tm.push_user_message("openai-responses", "next", &[]);
            let start = std::time::Instant::now();
            for _ in 0..20 {
                assert!(size.estimate(&tm.items, Some(&saved)) > tokens);
            }
            eprintln!(
                "usage checkpoint: {checkpoint:?}, enabled prefix check: {:?}",
                start.elapsed() / 20
            );
        }
        Ok(())
    }
}
