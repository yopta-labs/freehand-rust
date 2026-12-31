//! The list is a projection, never a source of session state for writes or model calls.
use crate::controller::strip_context_prefix;
use freehand_core::session::{sessions_root, SessionHandle, SessionRecord};
use memchr::memmem::Finder;
use serde::Deserialize;
use std::borrow::Cow;
use std::collections::HashMap;
use std::fs;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::SystemTime;
use tokio_util::sync::CancellationToken;

#[cfg(target_os = "linux")]
mod watch;

const JOURNAL: &str = "log/journal.jsonl";
const TEXT_BUDGET: usize = 16 * 1024 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified: SystemTime,
    size: u64,
    // Editors can replace a file or restore mtime after writing an equal-length string.
    #[cfg(unix)]
    identity: (u64, u64, i64, i64),
}

fn stamp(path: &Path) -> io::Result<Option<Stamp>> {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    let m = match fs::metadata(path) {
        Ok(m) => m,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e),
    };
    Ok(Some(Stamp {
        modified: m.modified()?,
        size: m.len(),
        #[cfg(unix)]
        identity: (m.dev(), m.ino(), m.ctime(), m.ctime_nsec()),
    }))
}

#[derive(PartialEq, Eq)]
struct Revision {
    config: Option<Stamp>,
    record: Option<Stamp>,
    meta: Option<Stamp>,
    journal: Option<Stamp>,
    transcript: Option<Stamp>,
    directory: Option<Stamp>,
}

impl Revision {
    fn read(dir: &Path) -> io::Result<Self> {
        Ok(Self {
            config: stamp(&dir.join("config.json"))?,
            record: stamp(&dir.join("session.json"))?,
            meta: stamp(&dir.join(".state/meta.json"))?,
            journal: stamp(&dir.join(JOURNAL))?,
            transcript: stamp(&dir.join("transcript.json"))?,
            // Legacy sessions without a creation date use the directory mtime.
            directory: stamp(dir)?,
        })
    }

    fn updated(&self, created: f64) -> f64 {
        [self.record, self.journal, self.transcript]
            .into_iter()
            .flatten()
            .filter_map(|s| s.modified.duration_since(SystemTime::UNIX_EPOCH).ok())
            .fold(created, |ts, d| ts.max(d.as_secs_f64()))
    }
}

pub(crate) struct Summary {
    pub id: String,
    pub record: SessionRecord,
    pub calls: u64,
    pub updated: f64,
    dir: PathBuf,
    text: OnceLock<Arc<VisibleText>>,
}

impl Summary {
    pub fn new(s: &SessionHandle, updated: f64) -> Self {
        Self {
            id: s.id.clone(),
            dir: s.dir.clone(),
            record: s.record.clone(),
            calls: s.meta.turn,
            updated,
            text: OnceLock::new(),
        }
    }

    pub fn title(&self) -> &str {
        if self.record.title.is_empty() {
            "New conversation"
        } else {
            &self.record.title
        }
    }
}

#[derive(Default)]
struct Store {
    rows: HashMap<PathBuf, (Revision, Arc<Summary>)>,
    bytes: usize,
    #[cfg(target_os = "linux")]
    watch: Option<watch::Watch>,
    #[cfg(target_os = "linux")]
    watch_unavailable: bool,
}

impl Store {
    fn refresh(&mut self, dir: PathBuf) {
        let new = Revision::read(&dir).ok();
        if self
            .rows
            .get(&dir)
            .is_some_and(|(r, _)| Some(r) == new.as_ref())
        {
            return;
        }
        let old = self.rows.remove(&dir);
        if let Some((_, row)) = &old {
            self.bytes -= row.text.get().map_or(0, |t| t.bytes());
        }
        let Some(revision) = new else { return };
        let Ok(s) = SessionHandle::load_dir(&dir) else {
            return;
        };
        let row = Summary::new(&s, revision.updated(s.record.created));
        // Renames, pins and updated usage totals do not change the journal offsets.
        if let Some((_, old)) = old.filter(|(r, _)| r.journal == revision.journal) {
            if let Some(text) = old.text.get() {
                self.bytes += text.bytes();
                let _ = row.text.set(Arc::clone(text));
            }
        }
        self.rows.insert(dir, (revision, Arc::new(row)));
    }
}

#[derive(Default)]
pub(crate) struct SessionIndex(Mutex<Store>);

impl SessionIndex {
    pub fn list(&self) -> Vec<Arc<Summary>> {
        self.scan(&sessions_root())
    }

    fn scan(&self, root: &Path) -> Vec<Arc<Summary>> {
        let mut store = self.0.lock().unwrap();
        #[cfg(target_os = "linux")]
        let dirty = store.watch.as_mut().and_then(|w| w.changed(root));
        #[cfg(not(target_os = "linux"))]
        let dirty: Option<std::collections::HashSet<PathBuf>> = None;
        if let Some(dirs) = dirty {
            for dir in dirs {
                store.refresh(dir);
            }
        } else {
            #[cfg(target_os = "linux")]
            if !store.watch_unavailable {
                store.watch = watch::Watch::new(root);
            }
            let Ok(entries) = fs::read_dir(root) else {
                *store = Store::default();
                return Vec::new();
            };
            let mut seen = std::collections::HashSet::with_capacity(store.rows.len());
            for entry in entries.flatten() {
                if entry.file_name().as_encoded_bytes().starts_with(b".")
                    || !entry.file_type().is_ok_and(|t| t.is_dir())
                {
                    continue;
                }
                let dir = entry.path();
                #[cfg(target_os = "linux")]
                if let Some(watch) = store.watch.as_mut() {
                    if watch.add(&dir).is_none() {
                        // Do not repeatedly allocate thousands of watches if we ran out of quota.
                        store.watch = None;
                        store.watch_unavailable = true;
                    }
                }
                seen.insert(dir.clone());
                store.refresh(dir);
            }
            store.rows.retain(|dir, _| seen.contains(dir));
            store.bytes = store
                .rows
                .values()
                .map(|(_, row)| row.text.get().map_or(0, |t| t.bytes()))
                .sum();
        }
        let mut rows: Vec<_> = store.rows.values().map(|(_, row)| row.clone()).collect();
        rows.sort_unstable_by(|a, b| {
            b.updated
                .total_cmp(&a.updated)
                .then_with(|| a.id.cmp(&b.id))
        });
        rows
    }

    pub fn matching_line(
        &self,
        row: &Arc<Summary>,
        term: &str,
        finder: &Finder<'_>,
        cancel: &CancellationToken,
    ) -> Option<String> {
        let path = row.dir.join(JOURNAL);
        if let Some(text) = row.text.get() {
            return text.find(&path, term, finder);
        }
        // Never hold the list lock while parsing a large journal. A concurrent delete/rewind
        // must not let this reader publish old text on a newer generation of the same chat.
        let (text, line) = VisibleText::load(&path, term, finder, cancel, TEXT_BUDGET).ok()?;
        let Some(text) = text else { return line };
        let bytes = text.bytes();
        let mut store = self.0.lock().unwrap();
        if bytes <= TEXT_BUDGET - store.bytes
            && store
                .rows
                .get(&row.dir)
                .is_some_and(|(_, current)| Arc::ptr_eq(row, current))
            && row.text.set(Arc::new(text)).is_ok()
        {
            store.bytes += bytes;
        }
        line
    }
}

// Only the two public message kinds are searchable. Avoid the rich-history decoder:
// it also resolves images, legacy output files and potentially multi-MiB tool payloads.
#[derive(Deserialize)]
struct Event<'a> {
    #[serde(borrow)]
    kind: Cow<'a, str>,
    #[serde(default, borrow)]
    text: Cow<'a, str>,
    queued: Option<bool>,
    context_only: Option<bool>,
    users: Option<usize>,
}

impl Event<'_> {
    fn visible(&self) -> Option<&str> {
        match self.kind.as_ref() {
            "user" if self.context_only != Some(true) => Some(strip_context_prefix(&self.text)),
            "assistant" => Some(&self.text),
            _ => None,
        }
    }
}

struct VisibleText {
    folded: Box<str>,
    // (folded byte offset, journal byte offset). Fetch only the winning record to
    // preserve its original case, even when Unicode lowercasing changes byte lengths.
    records: Box<[(usize, u64)]>,
}

impl VisibleText {
    fn bytes(&self) -> usize {
        self.folded.len() + std::mem::size_of_val(&*self.records)
    }

    fn load(
        path: &Path,
        term: &str,
        finder: &Finder<'_>,
        cancel: &CancellationToken,
        limit: usize,
    ) -> io::Result<(Option<Self>, Option<String>)> {
        let mut reader = BufReader::new(fs::File::open(path)?);
        let mut folded = String::new();
        let mut records = Vec::new();
        let mut turns = Vec::new();
        let mut buf = Vec::new();
        let mut offset = 0;
        // An oversized chat is still searchable in one pass. After the budget is
        // exhausted only keep the first matching line and its turn, not the tail.
        let mut overflow = false;
        let mut tail_hit = None;
        loop {
            if cancel.is_cancelled() {
                return Ok((None, None));
            }
            buf.clear();
            let size = reader.read_until(b'\n', &mut buf)?;
            if size == 0 {
                break;
            }
            let start = offset;
            offset += size as u64;
            let Ok(event) = serde_json::from_slice::<Event>(&buf) else {
                continue;
            };
            if event.kind == "rewind" {
                let keep = event.users.unwrap_or(0);
                if let Some(&(count, len)) = turns.get(keep) {
                    records.truncate(count);
                    folded.truncate(len);
                    turns.truncate(keep);
                    if tail_hit.as_ref().is_some_and(|(turn, _)| *turn > keep) {
                        tail_hit = None;
                    }
                }
            } else if let Some(text) = event.visible() {
                if event.kind == "user" && event.queued != Some(true) {
                    turns.push((records.len(), folded.len()));
                }
                if text.is_empty() {
                    continue;
                }
                if !overflow {
                    let lower = text.to_lowercase();
                    let bytes = (records.len() + 1) * std::mem::size_of::<(usize, u64)>();
                    overflow = folded.len() + lower.len() + 1 + bytes > limit;
                    if !overflow {
                        records.push((folded.len(), start));
                        folded.push_str(&lower);
                        folded.push('\n');
                    }
                }
                if overflow && tail_hit.is_none() {
                    tail_hit = matching_line(text, term).map(|line| (turns.len(), line));
                }
            }
        }
        let index = Self {
            folded: folded.into(),
            records: records.into(),
        };
        let hit = index
            .find(path, term, finder)
            .or_else(|| tail_hit.map(|(_, line)| line));
        Ok(((!overflow).then_some(index), hit))
    }

    fn find(&self, path: &Path, term: &str, finder: &Finder<'_>) -> Option<String> {
        let pos = finder.find(self.folded.as_bytes())?;
        let i = self.records.partition_point(|&(start, _)| start <= pos);
        let mut file = fs::File::open(path).ok()?;
        file.seek(SeekFrom::Start(self.records[i - 1].1)).ok()?;
        let mut buf = Vec::new();
        BufReader::new(file).read_until(b'\n', &mut buf).ok()?;
        let event: Event = serde_json::from_slice(&buf).ok()?;
        matching_line(event.visible()?, term)
    }
}

fn matching_line(text: &str, term: &str) -> Option<String> {
    let line = text.lines().find(|ln| ln.to_lowercase().contains(term))?;
    Some(line.trim().chars().take(120).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn oversized_chat_still_finds_live_lines_after_rewinds() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let file = tmp.path().join("journal");
        fs::write(
            &file,
            concat!(
                "{\"kind\":\"user\",\"text\":\"first\"}\n",
                "{\"kind\":\"user\",\"text\":\"gone hit\"}\n",
                "{\"kind\":\"rewind\",\"users\":1}\n",
                "{\"kind\":\"user\",\"text\":\"last HIT\"}\n",
            ),
        )?;
        let cancel = CancellationToken::new();
        for (term, expected) in [
            ("first", Some("first")),
            ("hit", Some("last HIT")),
            ("gone", None),
        ] {
            for limit in [0, 24, TEXT_BUDGET] {
                let (cache, line) =
                    VisibleText::load(&file, term, &Finder::new(term), &cancel, limit)?;
                assert_eq!(line.as_deref(), expected);
                assert_eq!(cache.is_some(), limit == TEXT_BUDGET);
            }
        }
        cancel.cancel();
        let (cache, line) =
            VisibleText::load(&file, "hit", &Finder::new("hit"), &cancel, TEXT_BUDGET)?;
        assert!(cache.is_none() && line.is_none());
        Ok(())
    }

    #[test]
    fn changes_are_local_and_retired_readers_cannot_repopulate_the_cache() -> io::Result<()> {
        let tmp = tempfile::tempdir()?;
        let root = tmp.path();
        let dir = root.join("demo");
        fs::create_dir(&dir)?;
        fs::write(dir.join("config.json"), "{}")?;
        let index = SessionIndex::default();
        let current = || index.scan(root).pop().unwrap();
        let search = |r: &Arc<Summary>| {
            index.matching_line(r, "live", &Finder::new("live"), &CancellationToken::new())
        };
        let original = current();
        assert!(Arc::ptr_eq(&original, &current()));
        fs::create_dir(dir.join("log"))?;
        let file = dir.join(JOURNAL);
        fs::write(&file, r#"{"kind":"user","text":"live"}"#)?;
        let row = current();
        assert!(!Arc::ptr_eq(&row, &original));
        search(&original);
        assert_eq!(index.0.lock().unwrap().bytes, 0);
        assert_eq!(search(&row).as_deref(), Some("live"));
        let used = index.0.lock().unwrap().bytes;
        assert!(used > 0);
        fs::write(
            dir.join("session.json"),
            r#"{"id":"demo","title":"updated"}"#,
        )?;
        let updated = current();
        assert_eq!(updated.title(), "updated");
        assert!(Arc::ptr_eq(
            row.text.get().unwrap(),
            updated.text.get().unwrap()
        ));
        assert_eq!(index.0.lock().unwrap().bytes, used);
        fs::rename(&file, dir.join("old"))?;
        fs::write(&file, r#"{"kind":"user","text":"dead"}"#)?;
        assert!(search(&current()).is_none());
        fs::remove_dir_all(&dir)?;
        assert!(index.scan(root).is_empty());
        assert_eq!(index.0.lock().unwrap().bytes, 0);
        Ok(())
    }
}
