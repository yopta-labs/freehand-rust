//! The session journal is the delivery receipt. A crash between appending a user event
//! and trimming the outbox must not present that message for a second send.
use crate::controller::QueuedMessage;
use anyhow::{ensure, Context, Result};
use freehand_core::config::write_atomic_0600;
use freehand_core::session::SessionHandle;
use serde::{Deserialize, Serialize};

use std::collections::VecDeque;
use std::fs;
use std::io::{BufRead, BufReader};
use std::path::PathBuf;

#[derive(Deserialize)]
struct Saved {
    session: String,
    revision: String,
    messages: VecDeque<QueuedMessage>,
}

pub(crate) struct Outbox {
    path: PathBuf,
    session: String,
    revision: Option<String>,
    pub recovered: bool,
}

impl Outbox {
    pub fn load(session: &SessionHandle) -> Result<(Self, VecDeque<QueuedMessage>)> {
        let mut this = Self {
            path: session.dir.join(".state/outbox.json"),
            session: session.id.clone(),
            revision: None,
            recovered: false,
        };
        let Some(mut saved) = this.read()? else {
            return Ok((this, VecDeque::new()));
        };
        this.revision = Some(saved.revision);
        let messages = &mut saved.messages;
        if !messages.is_empty() {
            #[derive(Deserialize)]
            struct Receipt {
                kind: String,
                queue_id: String,
            }
            let journal = session.dir.join("log/journal.jsonl");
            if journal.try_exists()? {
                let mut reader = BufReader::new(fs::File::open(journal)?);
                let mut line = Vec::new();
                while reader.read_until(b'\n', &mut line)? != 0 {
                    if let Ok(receipt) = serde_json::from_slice::<Receipt>(&line) {
                        if receipt.kind == "user" {
                            messages.retain(|m| m.id != receipt.queue_id);
                        }
                    }
                    line.clear();
                }
            }
            this.recovered = !messages.is_empty();
        }
        Ok((this, saved.messages))
    }

    fn read(&self) -> Result<Option<Saved>> {
        if !self.path.try_exists()? {
            return Ok(None);
        }
        ensure!(
            fs::symlink_metadata(&self.path)?.is_file(),
            "Invalid outbox path"
        );
        let saved: Saved = serde_json::from_slice(&fs::read(&self.path)?)
            .context("Cannot read saved message queue")?;
        ensure!(
            saved.session == self.session,
            "Queue is for a different conversation"
        );
        Ok(Some(saved))
    }

    pub fn write(&mut self, messages: Vec<&QueuedMessage>) -> Result<()> {
        let state = self.path.parent().unwrap();
        ensure!(
            fs::symlink_metadata(state)?.is_dir(),
            "Missing session storage"
        );
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(state.join("outbox.lock"))?;
        file.try_lock()
            .context("Another process is updating this queue")?;
        ensure!(
            self.read()?.map(|s| s.revision) == self.revision,
            "Queue changed in another process. Reopen this session."
        );
        let rev = uuid::Uuid::new_v4().simple().to_string();
        #[derive(Serialize)]
        struct Snapshot<'a> {
            session: &'a str,
            revision: &'a str,
            messages: Vec<&'a QueuedMessage>,
        }
        let doc = Snapshot {
            session: &self.session,
            revision: &rev,
            messages,
        };
        write_atomic_0600(&self.path, &serde_json::to_vec(&doc)?)?;
        self.revision = Some(rev);
        Ok(())
    }
}
