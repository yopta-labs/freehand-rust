//! One complete pending patch per browser flush. Keep SQLite's (client, seq) on disk so
//! replay after a crash between the SQLite commit and its ACK cannot undo a later save.
use freehand_core::config::write_atomic_0600;
use freehand_web::sqlite_state::WorkbenchStateStore;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub(super) struct Recovery {
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    batches: Vec<Batch>,
    // Existing installations stored bare key/value changes.
    #[serde(flatten)]
    legacy: Map<String, Value>,
    // A client cannot have requests still in flight across an app restart.
    #[serde(skip)]
    acked: BTreeMap<String, i64>,
    #[serde(skip)]
    unreadable: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Batch {
    client: String,
    seq: i64,
    revision: u64,
    #[serde(default)]
    base: i64,
    changes: Map<String, Value>,
}

impl Recovery {
    pub(super) fn load(path: &Path) -> Self {
        match fs::read(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            result => result
                .ok()
                .and_then(|data| serde_json::from_slice(&data).ok())
                .unwrap_or_else(|| Self {
                    unreadable: true,
                    ..Self::default()
                }),
        }
    }

    fn ensure_readable(&self) -> Result<(), String> {
        if self.unreadable {
            return Err("The desktop recovery file could not be read and was preserved.".into());
        }
        Ok(())
    }

    fn persist(&self, path: &Path) -> Result<(), String> {
        if self.legacy.is_empty() && self.batches.is_empty() {
            return match fs::remove_file(path) {
                Ok(()) => Ok(()),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                Err(_) => Err("Cannot clear the desktop recovery copy".into()),
            };
        }
        let bytes = serde_json::to_vec(self).map_err(|e| e.to_string())?;
        if bytes.len() > 96_000_000 {
            return Err("Draft recovery storage exceeds 96 MB".into());
        }
        write_atomic_0600(path, &bytes).map_err(|_| "Cannot save the desktop recovery copy".into())
    }

    pub(super) fn update(&mut self, path: &Path, payload: &Value, ack: bool) -> Result<(), String> {
        self.ensure_readable()?;
        let mut next = self.clone();
        let changes = payload["changes"]
            .as_object()
            .ok_or("Missing draft changes")?;
        if changes
            .keys()
            .any(|key| !super::is_allowed_recovery_key(key) || key.len() > 200)
        {
            return Err("Invalid UI preference key".into());
        }
        if payload.get("client").is_some() || payload.get("seq").is_some() {
            let client = payload["client"]
                .as_str()
                .filter(|id| !id.is_empty() && id.len() <= 80)
                .ok_or("Invalid recovery client")?;
            let seq = payload["seq"]
                .as_i64()
                .filter(|&n| n > 0)
                .ok_or("Invalid recovery sequence")?;
            if self.acked.get(client).is_some_and(|&n| n >= seq) {
                return Ok(());
            }
            if ack {
                // A pagehide flush also covers the previous request, even if it is still in flight.
                next.batches.retain(|b| b.client != client || b.seq > seq);
                next.acked.insert(client.to_owned(), seq);
            } else {
                let revision = payload["revision"]
                    .as_u64()
                    .ok_or("Missing draft revision")?;
                if next
                    .batches
                    .iter()
                    .any(|b| b.client == client && b.seq == seq && b.revision >= revision)
                {
                    return Ok(());
                }
                next.batches.retain(|b| b.client != client || b.seq != seq);
                next.batches.push(Batch {
                    client: client.to_owned(),
                    seq,
                    revision,
                    base: payload["base"].as_i64().unwrap_or(0),
                    changes: changes.clone(),
                });
            }
        } else {
            next.update_legacy(changes, ack);
        }
        next.persist(path)?;
        *self = next;
        Ok(())
    }

    fn update_legacy(&mut self, changes: &Map<String, Value>, ack: bool) {
        for (key, value) in changes {
            if let Some(delta) = value.as_object() {
                let mut merged = self
                    .legacy
                    .get(key)
                    .and_then(Value::as_object)
                    .cloned()
                    .unwrap_or_default();
                for (id, part) in delta {
                    if !ack {
                        merged.insert(id.clone(), part.clone());
                    } else if merged.get(id) == Some(part) {
                        merged.remove(id);
                    }
                }
                if merged.is_empty() {
                    self.legacy.remove(key);
                } else {
                    self.legacy.insert(key.clone(), Value::Object(merged));
                }
            } else if !ack {
                self.legacy.insert(key.clone(), value.clone());
            } else if self.legacy.get(key) == Some(value) {
                self.legacy.remove(key);
            }
        }
    }

    pub(super) fn replay(
        &mut self,
        path: &Path,
        store: &WorkbenchStateStore,
    ) -> Result<(), String> {
        self.ensure_readable()?;
        if self.batches.is_empty() && self.legacy.is_empty() {
            return Ok(());
        }
        if !self.legacy.is_empty() {
            store
                .replay_changes(&self.legacy, None, None, 0)
                .map_err(|e| e.to_string())?;
        }
        for batch in &self.batches {
            store
                .replay_changes(
                    &batch.changes,
                    Some(&batch.client),
                    Some(batch.seq),
                    batch.base,
                )
                .map_err(|e| e.to_string())?;
        }
        let empty = Recovery::default();
        empty.persist(path)?;
        *self = empty;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn unreadable_recovery_file_is_never_replaced_by_an_ack() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("drafts.json");
        fs::write(&path, "{").unwrap();
        let mut recovery = Recovery::load(&path);
        let payload = json!({"changes":{}, "client":"test", "seq":1});
        assert!(recovery.update(&path, &payload, true).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{");
    }

    #[test]
    fn reordered_writes_replay_only_unacknowledged_revisions() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("drafts.json");
        let store = WorkbenchStateStore::open_at(tmp.path().join("test.sqlite3")).unwrap();
        let mut recovery = Recovery::default();
        let patch = |seq: i64, rev: u64, text: &str| {
            json!({"client":"page", "seq":seq, "revision":rev,
            "changes":{"freehand.drafts":{"chat":text}}})
        };
        let first = patch(1, 1, "old");
        let latest = patch(2, 3, "latest");
        recovery.update(&path, &latest, false).unwrap();
        recovery
            .update(&path, &patch(2, 2, "stale"), false)
            .unwrap();
        recovery.update(&path, &first, true).unwrap();
        recovery.update(&path, &first, false).unwrap();
        assert_eq!(recovery.batches.len(), 1);
        assert_eq!(
            recovery.batches[0].changes["freehand.drafts"]["chat"],
            "latest"
        );
        let mut after_crash: Recovery = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
        store
            .try_apply_changes(
                patch(3, 4, "already saved")["changes"].as_object().unwrap(),
                Some("page"),
                Some(3),
            )
            .unwrap();
        after_crash.replay(&path, &store).unwrap();
        assert!(store.bootstrap_js().contains("already saved"));
        recovery.update(&path, &latest, true).unwrap();
        recovery.update(&path, &latest, false).unwrap();
        assert!(!path.exists());
        assert!(recovery
            .update(tmp.path(), &patch(4, 5, "disk full"), false)
            .is_err());
        assert!(recovery.batches.is_empty());
        recovery
            .update(&path, &patch(4, 5, "retry"), false)
            .unwrap();
        assert!(recovery
            .update(tmp.path(), &patch(4, 5, "retry"), true)
            .is_err());
        assert_eq!(recovery.batches.len(), 1);
    }

    #[test]
    fn orphaned_window_cannot_replace_newer_text_or_resurrect_a_deletion() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("recovery.json");
        let db = tmp.path().join("test.sqlite3");
        let store = WorkbenchStateStore::open_at(db.clone()).unwrap();
        let mut recovery = Recovery::default();
        let old = json!({"client":"before-reload", "seq":1, "revision":1, "changes":{
            "freehand.drafts":{"chat":"old", "other":"unrelated", "cleared":"old"},
            "freehand.draftImages":{"chat":[{"name":"old.png"}]},
            "freehand.commitDrafts":{"repo":"uncommitted"}
        }});
        recovery.update(&path, &old, false).unwrap();
        let new = json!({"client":"after-reload", "seq":1, "revision":1, "changes":{
            "freehand.drafts":{"chat":"new", "cleared":null}
        }});
        recovery.update(&path, &new, false).unwrap();
        store
            .try_apply_changes(
                new["changes"].as_object().unwrap(),
                Some("after-reload"),
                Some(1),
            )
            .unwrap();
        recovery.update(&path, &new, true).unwrap();
        drop(store);
        let reopened = WorkbenchStateStore::open_at(db).unwrap();
        let backup = fs::read(&path).unwrap();
        for _ in 0..2 {
            // Replaying the same copy after an interrupted cleanup must not duplicate it.
            fs::write(&path, &backup).unwrap();
            Recovery::load(&path).replay(&path, &reopened).unwrap();
            let snap = reopened.snapshot_json();
            let dict =
                |key: &str| serde_json::from_str::<Value>(snap[key].as_str().unwrap()).unwrap();
            assert_eq!(
                dict("freehand.drafts"),
                json!({"chat":"new","other":"unrelated"})
            );
            assert_eq!(dict("freehand.commitDrafts"), json!({"repo":"uncommitted"}));
            assert_eq!(dict("freehand.draftImages"), json!({}));
            let conflicts = dict("freehand.recoveredDrafts");
            let copies = conflicts.as_object().unwrap();
            assert_eq!(copies.len(), 3);
            assert!(copies
                .values()
                .any(|v| v["draft"] == "chat" && v["value"] == "old"));
            assert!(copies.values().any(|v| v["value"][0]["name"] == "old.png"));
            assert!(!path.exists());
        }
    }
}
