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
use uuid::Uuid;

// Recent browser submissions, not queue ids: an interrupted POST can outlive its queue entry.
const RECEIPT_LIMIT: usize = 64;

#[derive(Deserialize)]
struct Saved {
    session: String,
    revision: String,
    messages: VecDeque<QueuedMessage>,
    #[serde(default)]
    accepted: VecDeque<Uuid>,
}

pub(crate) struct Outbox {
    path: PathBuf,
    session: String,
    revision: Option<String>,
    accepted: VecDeque<Uuid>,
    pub recovered: bool,
}

impl Outbox {
    pub fn load(session: &SessionHandle) -> Result<(Self, VecDeque<QueuedMessage>)> {
        let mut this = Self {
            path: session.dir.join(".state/outbox.json"),
            session: session.id.clone(),
            revision: None,
            accepted: VecDeque::new(),
            recovered: false,
        };
        let Some(mut saved) = this.read()? else {
            return Ok((this, VecDeque::new()));
        };
        this.revision = Some(saved.revision);
        this.accepted = saved.accepted;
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

    pub fn accepted(&self, id: Uuid) -> bool {
        self.accepted.contains(&id)
    }

    pub fn write(&mut self, messages: Vec<&QueuedMessage>, send_id: Option<Uuid>) -> Result<()> {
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
            accepted: &'a VecDeque<Uuid>,
        }
        // A failed write must not acknowledge the submission, even in the live controller.
        let mut accepted = self.accepted.clone();
        if let Some(id) = send_id {
            accepted.push_front(id);
            accepted.truncate(RECEIPT_LIMIT);
        }
        let doc = Snapshot {
            accepted: &accepted,
            session: &self.session,
            revision: &rev,
            messages,
        };
        write_atomic_0600(&self.path, &serde_json::to_vec(&doc)?)?;
        self.revision = Some(rev);
        self.accepted = accepted;
        Ok(())
    }
}
