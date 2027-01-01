//! The final journal line is the commit record, including for the web outbox. All protected
//! files are replaced by rename, never edited in place, so links retain the old versions
//! without copying a long transcript. Only a holder of both session locks may recover them.
use super::*;
use std::io::{Seek, SeekFrom};

const PENDING: &str = ".state/pending-input";
const STAGING: &str = ".state/staging-input";
const FILES: &[&str] = &[
    "transcript.json",
    ".state/transcript.last_good.json",
    "messages.json",
    ".state/meta.json",
    "config.json",
    "snapshots.json",
    ".state/overwritten_backup.json",
];

#[derive(Serialize, Deserialize)]
struct Manifest {
    operation: String,
    offset: u64,
    files: Vec<bool>,
}

pub(crate) struct Checkpoint {
    dir: PathBuf,
    operation: String,
    pending: bool,
    pub(crate) store: Option<fs::File>,
}

fn backup(source: &Path, target: &Path) -> Result<()> {
    anyhow::ensure!(
        fs::symlink_metadata(source)?.is_file(),
        "Invalid checkpoint file"
    );
    if fs::hard_link(source, target).is_err() {
        fs::copy(source, target)?;
    }
    Ok(())
}

fn clear_staging(dir: &Path) -> Result<()> {
    match fs::remove_dir_all(dir.join(STAGING)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

fn finish(dir: &Path) -> Result<()> {
    // Never leave a half-deleted rollback set where recovery could pick it up.
    fs::rename(dir.join(PENDING), dir.join(STAGING))?;
    let _ = clear_staging(dir);
    Ok(())
}

impl Checkpoint {
    pub(crate) fn begin(dir: &Path) -> Result<Self> {
        Self::stage(dir)
            .context("Could not prepare an execution checkpoint. Check session storage.")
    }

    fn stage(dir: &Path) -> Result<Self> {
        clear_staging(dir)?;
        let staged = dir.join(STAGING);
        fs::create_dir(&staged)?;
        let offset = match fs::symlink_metadata(dir.join("log/journal.jsonl")) {
            Ok(m) => {
                anyhow::ensure!(m.is_file(), "Invalid journal path");
                m.len()
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => 0,
            Err(e) => return Err(e.into()),
        };
        let operation = uuid::Uuid::new_v4().simple().to_string();
        let mut files = Vec::new();
        for (i, path) in FILES.iter().enumerate() {
            let original = dir.join(path);
            let exists = match fs::symlink_metadata(&original) {
                Ok(_) => true,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                Err(e) => return Err(e.into()),
            };
            if exists {
                backup(&original, &staged.join(i.to_string()))?;
            }
            files.push(exists);
        }
        let manifest = Manifest {
            operation: operation.clone(),
            offset,
            files,
        };
        write_atomic_0600(&staged.join("manifest"), &serde_json::to_vec(&manifest)?)?;
        fs::rename(staged, dir.join(PENDING))?;
        Ok(Self {
            dir: dir.into(),
            operation,
            pending: true,
            store: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn interrupt(mut self) {
        self.pending = false;
    }

    pub(crate) fn operation(&self) -> &str {
        &self.operation
    }

    pub(crate) fn pending_dir(&self) -> PathBuf {
        self.dir.join(PENDING)
    }

    pub(crate) fn abort(mut self, cause: anyhow::Error) -> anyhow::Error {
        self.pending = false;
        match resolve(&self.dir, false, self.store.is_some()) {
            Ok(()) => cause,
            Err(e) => anyhow!(
                "Partial restore: {cause}. Recovery failed: {e:#}. Backups: {}",
                self.pending_dir().display()
            ),
        }
    }

    // Standalone file restores do not append a conversation event. The atomic rename
    // itself commits them, so an interrupted apply will always roll back on first open.
    pub(crate) fn commit_files(mut self) -> Result<()> {
        if let Err(e) = finish(&self.dir) {
            return Err(self.abort(e));
        }
        self.pending = false;
        Ok(())
    }

    pub(crate) fn commit(
        mut self,
        session: &SessionHandle,
        kind: &str,
        mut event: Value,
    ) -> Result<()> {
        event["operation"] = json!(self.operation);
        if let Err(e) = session.checkpoint_event(kind, event) {
            return Err(self.abort(e));
        }
        self.pending = false;
        // A crash or cleanup failure here leaves a receipt: future recovery keeps the new files.
        let _ = finish(&self.dir);
        Ok(())
    }
}

impl Drop for Checkpoint {
    fn drop(&mut self) {
        if self.pending {
            // The caller knows the write failed. The journal itself may be unavailable, so
            // consult it only when recovering an operation whose outcome is unknown after a crash.
            let _ = resolve(&self.dir, false, self.store.is_some());
        }
    }
}

pub(super) fn pending(dir: &Path) -> Result<bool> {
    Ok(dir.join(PENDING).try_exists()?)
}

pub(super) fn recover(dir: &Path) -> Result<()> {
    resolve(dir, true, false)
}

fn resolve(dir: &Path, check_receipt: bool, store_locked: bool) -> Result<()> {
    let pending = dir.join(PENDING);
    if !pending.try_exists()? {
        return Ok(());
    }
    anyhow::ensure!(
        fs::symlink_metadata(&pending)?.is_dir(),
        "Invalid checkpoint folder"
    );
    let manifest: Manifest = serde_json::from_slice(&fs::read(pending.join("manifest"))?)?;
    anyhow::ensure!(
        manifest.files.len() == FILES.len() || manifest.files.len() == FILES.len() - 1,
        "Unknown checkpoint format"
    );
    let journal = dir.join("log/journal.jsonl");
    if check_receipt && (journal.try_exists()? || manifest.offset != 0) {
        let mut file = fs::File::open(journal)?;
        anyhow::ensure!(
            file.metadata()?.len() >= manifest.offset,
            "Session journal was truncated"
        );
        file.seek(SeekFrom::Start(manifest.offset))?;
        for line in BufReader::new(file).split(b'\n') {
            if let Ok(event) = serde_json::from_slice::<Value>(&line?) {
                if event["operation"] == manifest.operation {
                    return finish(dir);
                }
            }
        }
    }
    crate::snapshots::worktree::recover(dir, &pending, store_locked)
        .with_context(|| format!("Incomplete file restore. Backups: {}", pending.display()))?;
    // Keep originals until *every* replacement succeeds, even if interrupted during recovery.
    for (i, path) in FILES.iter().take(manifest.files.len()).enumerate() {
        let target = dir.join(path);
        if manifest.files[i] {
            let temp = pending.join("restore");
            if temp.try_exists()? {
                fs::remove_file(&temp)?;
            }
            backup(&pending.join(i.to_string()), &temp)?;
            fs::rename(temp, target)?;
        } else if target.try_exists()? {
            fs::remove_file(target)?;
        }
    }
    finish(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn open_for_resume_reads_the_restored_configuration_on_the_first_try() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let config = dir.join("config.json");
        fs::write(&config, br#"{"reasoning_effort":"high"}"#)?;
        let guard = lock_session(dir)?;
        let mut cp = Checkpoint::begin(dir)?;
        write_atomic_0600(&config, br#"{"reasoning_effort":"low"}"#)?;
        assert!(SessionHandle::open_dir(dir).is_err());
        cp.pending = false; // killed before recording the user event
        drop(guard);
        let restored = SessionHandle::open_dir(dir)?;
        assert_eq!(restored.config.reasoning_effort, "high");
        let _admitted = crate::agent::Agent::prepare_turn(restored)?;
        Ok(())
    }

    #[test]
    fn rejected_commit_rolls_back_after_real_file_replacements() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        fs::write(dir.join("config.json"), "{}")?;
        let _guard = lock_session(dir)?;
        let session = SessionHandle::load_dir(dir)?;
        fs::write(dir.join("transcript.json"), "before")?;
        let cp = Checkpoint::begin(dir)?;
        write_atomic_0600(&dir.join("transcript.json"), b"rejected")?;
        write_atomic_0600(&dir.join("messages.json"), b"rejected")?;
        fs::write(dir.join("log"), "unavailable")?;
        assert!(cp
            .commit(&session, "user", json!({"text":"rejected"}))
            .is_err());
        assert_eq!(fs::read_to_string(dir.join("transcript.json"))?, "before");
        assert!(!dir.join("messages.json").exists());
        assert!(!dir.join(PENDING).exists());
        Ok(())
    }

    #[test]
    fn interrupted_writes_keep_only_committed_inputs() -> Result<()> {
        for count in 0..=FILES.len() {
            for committed in [false, true] {
                let root = tempfile::tempdir()?;
                let dir = root.path();
                fs::create_dir(dir.join("log"))?;
                let guard = lock_session(dir)?;
                for name in &FILES[..4] {
                    fs::write(dir.join(name), "before")?;
                }
                let mut cp = Checkpoint::begin(dir)?;
                for name in &FILES[..count] {
                    write_atomic_0600(&dir.join(name), b"after")?;
                }
                let receipt = json!({"kind":"user", "operation": cp.operation}).to_string();
                let len = if committed {
                    receipt.len()
                } else {
                    receipt.len() / 2
                };
                fs::write(dir.join("log/journal.jsonl"), &receipt[..len])?;
                cp.pending = false; // simulate process death before cleanup
                drop(guard);
                let _guard = lock_session(dir)?;
                for (i, name) in FILES.iter().enumerate() {
                    let expected = if committed && i < count {
                        Some("after")
                    } else if i < 4 {
                        Some("before")
                    } else {
                        None
                    };
                    assert_eq!(fs::read_to_string(dir.join(name)).ok().as_deref(), expected);
                }
                assert!(!dir.join(PENDING).exists());
            }
        }
        Ok(())
    }
}
