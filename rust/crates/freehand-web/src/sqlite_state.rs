use anyhow::{bail, Context, Result};
use freehand_core::config::{ensure_dir_0700, freehand_home};
use rusqlite::{params, Connection, OptionalExtension};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

const MAX_VALUE_BYTES: usize = 48_000_000;
const MAX_TOTAL_BYTES: i64 = 96_000_000;

const RECOVERED: &str = "freehand.recoveredDrafts";

// A later edit to text also invalidates a recovery patch to that chat's files and vice versa.
fn draft_group(key: &str) -> Option<&'static str> {
    match key {
        "freehand.drafts" | "freehand.draftImages" | "freehand.draftFiles" => Some("chat"),
        "freehand.commitDrafts" => Some("commit"),
        "freehand.pendingSends" => Some("send"),
        _ => None,
    }
}

fn changed_in_another_window(
    conn: &Connection,
    scope: &str,
    draft: &str,
    client: &str,
    replay_base: Option<i64>,
) -> Result<bool> {
    let Some(base) = replay_base else {
        return Ok(false);
    };
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM draft_versions WHERE scope=?1 AND draft=?2
         AND version>?3 AND (client!=?4 OR ?4=''))",
        params![scope, draft, base, client],
        |r| r.get(0),
    )?)
}

fn dictionary(conn: &Connection, key: &str) -> Result<Map<String, Value>> {
    let raw: Option<String> = conn
        .query_row("SELECT value FROM ui WHERE key=?", [key], |r| r.get(0))
        .optional()?;
    Ok(raw
        .map(|s| serde_json::from_str(&s))
        .transpose()?
        .unwrap_or_default())
}

fn save_dictionary(conn: &Connection, key: &str, values: Map<String, Value>) -> Result<()> {
    let value = serde_json::to_string(&values)?;
    if value.len() > MAX_VALUE_BYTES {
        bail!("UI state is too large or invalid.");
    }
    conn.execute(
        "INSERT OR REPLACE INTO ui (key, value) VALUES (?1, ?2)",
        params![key, value],
    )?;
    Ok(())
}

const ALLOWED_TOP_KEYS: &[&str] = &[
    "folded", "next", "theme", "sidebar", "drawer", "codeWrap", "wide", "noside",
];

fn is_allowed_ui_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 200
        && (key.starts_with("freehand.") || ALLOWED_TOP_KEYS.contains(&key))
}

/// Persistent Workbench UI state store backed by `~/.freehand/workbench.sqlite3` (WAL mode, `0600`).
/// Supports per-subkey dictionary merging (e.g. `freehand.drafts`, `freehand.draftImages`,
/// `freehand.draftFiles`, `freehand.seen`) and monotonic `(key, client, seq)` revision guards.
pub struct WorkbenchStateStore {
    path: PathBuf,
    conn: Mutex<Option<Connection>>,
}

impl WorkbenchStateStore {
    pub fn load() -> Self {
        let root = freehand_home();
        let _ = ensure_dir_0700(&root);
        let path = root.join("workbench.sqlite3");
        let conn = Self::connect(&path).ok();
        Self {
            path,
            conn: Mutex::new(conn),
        }
    }

    pub fn open_at(path: PathBuf) -> Result<Self> {
        let conn = Self::connect(&path)?;
        Ok(Self {
            path,
            conn: Mutex::new(Some(conn)),
        })
    }

    fn connect(path: &Path) -> Result<Connection> {
        if let Some(parent) = path.parent() {
            ensure_dir_0700(parent)?;
        }
        let mut conn = Connection::open(path)
            .with_context(|| format!("failed opening workbench sqlite db {}", path.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
        }
        conn.busy_timeout(Duration::from_secs(10))?;
        let _ = conn.pragma_update(None, "journal_mode", "WAL");
        Self::init_schema(&mut conn)?;
        Ok(conn)
    }

    fn init_schema(conn: &mut Connection) -> Result<()> {
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS ui (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE IF NOT EXISTS revisions (key TEXT, client TEXT, seq INTEGER, PRIMARY KEY (key, client));",
        )?;
        let installed: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type='table' AND name='draft_versions')",
            [], |r| r.get(0),
        )?;
        if installed {
            return Ok(());
        }
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        // Keep a high-water mark per writer. A later image save by A must not hide an
        // intervening text save by B when replaying an older, unacknowledged patch from A.
        tx.execute_batch(
            "CREATE TABLE IF NOT EXISTS draft_versions (
                version INTEGER PRIMARY KEY AUTOINCREMENT, scope TEXT NOT NULL, draft TEXT NOT NULL,
                client TEXT NOT NULL, UNIQUE(scope, draft, client));",
        )?;
        // A pre-upgrade recovery file has no base. Protect already committed values and
        // deletion receipts even when the previous client never wrote draft_versions.
        for key in [
            "freehand.drafts",
            "freehand.draftImages",
            "freehand.draftFiles",
            "freehand.commitDrafts",
            "freehand.pendingSends",
        ] {
            tx.execute(
                "INSERT OR IGNORE INTO draft_versions(scope,draft,client)
                 SELECT ?1,j.key,'' FROM ui,json_each(CASE WHEN json_valid(ui.value) THEN ui.value ELSE '{}' END) j
                 WHERE ui.key=?2 AND j.key IS NOT NULL
                 UNION SELECT ?1,substr(key,length(?2)+2),'' FROM revisions WHERE instr(key,?2||char(31))=1",
                params![draft_group(key), key],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn snapshot(&self) -> Result<(Value, i64)> {
        let mut slot = self.conn.lock().unwrap();
        let conn = match slot.as_mut() {
            Some(conn) => conn,
            None => slot.insert(Self::connect(&self.path)?),
        };
        let tx = conn.transaction()?;
        let revision = tx.query_row(
            "SELECT COALESCE(MAX(version),0) FROM draft_versions",
            [],
            |r| r.get(0),
        )?;
        let mut out = Map::new();
        {
            let mut stmt = tx.prepare("SELECT key, value FROM ui ORDER BY key")?;
            let mut rows = stmt.query([])?;
            while let Some(row) = rows.next()? {
                out.insert(row.get(0)?, Value::String(row.get(1)?));
            }
        }
        tx.commit()?;
        Ok((Value::Object(out), revision))
    }

    pub fn snapshot_json(&self) -> Value {
        self.snapshot()
            .map(|(data, _)| data)
            .unwrap_or_else(|_| json!({}))
    }

    pub fn bootstrap_js(&self) -> String {
        let (snap, base) = self.snapshot().unwrap_or_else(|_| (json!({}), 0));
        let safe = snap.to_string().replace('<', "\\u003c");
        format!("window.freehandSavedState={safe};\nwindow.freehandDraftRevision={base};\n")
    }

    pub fn apply_changes(
        &self,
        changes: &Map<String, Value>,
        client: Option<&str>,
        seq: Option<i64>,
    ) {
        let _ = self.try_apply_changes(changes, client, seq);
    }

    pub fn try_apply_changes(
        &self,
        changes: &Map<String, Value>,
        client: Option<&str>,
        seq: Option<i64>,
    ) -> Result<()> {
        self.apply(changes, client, seq, None)
    }

    pub fn replay_changes(
        &self,
        changes: &Map<String, Value>,
        client: Option<&str>,
        seq: Option<i64>,
        base: i64,
    ) -> Result<()> {
        self.apply(changes, client, seq, Some(base))
    }

    fn apply(
        &self,
        changes: &Map<String, Value>,
        client: Option<&str>,
        seq: Option<i64>,
        replay_base: Option<i64>,
    ) -> Result<()> {
        if changes.len() > 100 {
            bail!("Invalid UI state patch.");
        }
        let client_id = client.unwrap_or("");
        if client_id.len() > 80 {
            bail!("Invalid draft revision.");
        }
        if let Some(s) = seq {
            if s < 0 {
                bail!("Invalid draft revision.");
            }
        }

        // A successful HTTP save acknowledges and removes the desktop recovery copy.
        let mut slot = self.conn.lock().unwrap();
        let conn = match slot.as_mut() {
            Some(conn) => conn,
            None => slot.insert(Self::connect(&self.path)?),
        };
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;

        let check_and_record_newer = |rev_key: &str| -> Result<bool> {
            let Some(s) = seq else {
                return Ok(true);
            };
            if client_id.is_empty() {
                return Ok(true);
            }
            let prev: Option<i64> = tx
                .query_row(
                    "SELECT seq FROM revisions WHERE key = ?1 AND client = ?2",
                    params![rev_key, client_id],
                    |r| r.get(0),
                )
                .optional()?;
            if let Some(old_seq) = prev {
                if old_seq >= s {
                    return Ok(false);
                }
            }
            tx.execute(
                "INSERT OR REPLACE INTO revisions (key, client, seq) VALUES (?1, ?2, ?3)",
                params![rev_key, client_id, s],
            )?;
            Ok(true)
        };

        let mut touched = BTreeSet::new();
        let mut conflicts = Map::new();
        for (key, patch) in changes {
            if !is_allowed_ui_key(key) {
                bail!("Unknown UI state key.");
            }

            let group = draft_group(key);
            let normalized;
            // Legacy whole-dictionary writes, including clears, must not bypass tombstones.
            let patch = if group.is_some() && !patch.is_object() {
                let mut delta: Map<String, Value> = match patch {
                    Value::Null => Map::new(),
                    Value::String(raw) => serde_json::from_str(raw)?,
                    _ => bail!("Invalid draft dictionary"),
                };
                for (name, _) in dictionary(&tx, key)? {
                    delta.entry(name).or_insert(Value::Null);
                }
                normalized = Value::Object(delta);
                &normalized
            } else {
                patch
            };
            match patch {
                Value::Object(submap) => {
                    let mut merged = dictionary(&tx, key)?;
                    for (sub_k, sub_v) in submap {
                        let composite_rev = format!("{key}\x1f{sub_k}");
                        if !check_and_record_newer(&composite_rev)? {
                            continue;
                        }
                        if let Some(scope) = group {
                            if changed_in_another_window(&tx, scope, sub_k, client_id, replay_base)?
                            {
                                if !sub_v.is_null() && merged.get(sub_k) != Some(sub_v) {
                                    let mut hash = Sha256::new();
                                    serde_json::to_writer(
                                        &mut hash,
                                        &(client, seq, key, sub_k, sub_v),
                                    )?;
                                    conflicts.insert(
                                        hex::encode(hash.finalize()),
                                        json!({"key": key, "draft": sub_k, "value": sub_v}),
                                    );
                                }
                                continue;
                            }
                            touched.insert((scope, sub_k.clone()));
                        }
                        if sub_v.is_null() {
                            merged.remove(sub_k);
                        } else {
                            merged.insert(sub_k.clone(), sub_v.clone());
                        }
                    }

                    save_dictionary(&tx, key, merged)?;
                }
                Value::Null => {
                    if !check_and_record_newer(key)? {
                        continue;
                    }
                    tx.execute("DELETE FROM ui WHERE key = ?1", params![key])?;
                }
                Value::String(s) => {
                    if !check_and_record_newer(key)? {
                        continue;
                    }
                    if s.len() > MAX_VALUE_BYTES {
                        bail!("UI state is too large or invalid.");
                    }
                    tx.execute(
                        "INSERT OR REPLACE INTO ui (key, value) VALUES (?1, ?2)",
                        params![key, s],
                    )?;
                }
                other => {
                    if !check_and_record_newer(key)? {
                        continue;
                    }
                    let serialized = serde_json::to_string(other)?;
                    if serialized.len() > MAX_VALUE_BYTES {
                        bail!("UI state is too large or invalid.");
                    }
                    tx.execute(
                        "INSERT OR REPLACE INTO ui (key, value) VALUES (?1, ?2)",
                        params![key, serialized],
                    )?;
                }
            }
        }

        // Update after comparing every part of the batch to the same committed snapshot.
        for (scope, draft) in touched {
            tx.execute(
                "INSERT OR REPLACE INTO draft_versions(scope,draft,client) VALUES (?1,?2,?3)",
                params![scope, draft, client_id],
            )?;
        }
        if !conflicts.is_empty() {
            let mut recovered = dictionary(&tx, RECOVERED)?;
            recovered.extend(conflicts);
            save_dictionary(&tx, RECOVERED, recovered)?;
        }

        let total_bytes: i64 = tx.query_row(
            "SELECT COALESCE(SUM(length(CAST(value AS BLOB))), 0) FROM ui",
            [],
            |r| r.get(0),
        )?;
        if total_bytes > MAX_TOTAL_BYTES {
            bail!("Saved drafts exceed 96 MB. Remove some attachments before saving more.");
        }

        tx.commit()?;
        Ok(())
    }

    pub fn byte_size(&self) -> u64 {
        let base = fs::metadata(&self.path).map(|m| m.len()).unwrap_or(0);
        let wal_path = PathBuf::from(format!("{}-wal", self.path.display()));
        let wal = fs::metadata(wal_path).map(|m| m.len()).unwrap_or(0);
        base + wal
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_base_is_per_draft_not_per_window_or_whole_database() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let store = WorkbenchStateStore::open_at(tmp.path().join("ui.sqlite3"))?;
        let write = |client, seq, changes: Value| {
            store.try_apply_changes(changes.as_object().unwrap(), Some(client), Some(seq))
        };
        write(
            "web",
            1,
            json!({"freehand.drafts":{"a":"before","b":"before"}}),
        )?;
        let base = store.snapshot()?.1;
        write("desktop", 1, json!({"freehand.drafts":{"a":"in flight"}}))?;
        write(
            "web",
            2,
            json!({"freehand.draftFiles":{"b":[{"name":"file"}]}}),
        )?;
        write(
            "desktop",
            3,
            json!({"freehand.draftImages":{"b":[{"name":"separate"}]}}),
        )?;
        let backup = json!({"freehand.drafts":{"a":"local","b":"older","c":"independent"}});
        store.replay_changes(backup.as_object().unwrap(), Some("desktop"), Some(2), base)?;
        let (snapshot, revision) = store.snapshot()?;
        let drafts: Value = serde_json::from_str(snapshot["freehand.drafts"].as_str().unwrap())?;
        assert_eq!(drafts, json!({"a":"local","b":"before","c":"independent"}));
        let conflicts: Value = serde_json::from_str(snapshot[RECOVERED].as_str().unwrap())?;
        assert_eq!(conflicts.as_object().unwrap().len(), 1);
        assert!(revision > base);
        let newer = json!({"freehand.drafts":{"b":"new"}});
        store.replay_changes(
            newer.as_object().unwrap(),
            Some("new-window"),
            Some(1),
            revision,
        )?;
        let snap = store.snapshot_json();
        assert_eq!(
            serde_json::from_str::<Value>(snap["freehand.drafts"].as_str().unwrap())?["b"],
            "new"
        );
        Ok(())
    }

    #[test]
    fn old_database_protects_confirmed_and_cleared_drafts_on_first_replay() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let path = tmp.path().join("ui.sqlite3");
        let previous = Connection::open(&path)?;
        previous.execute_batch(
            "CREATE TABLE ui (key TEXT PRIMARY KEY, value TEXT NOT NULL);
             CREATE TABLE revisions (key TEXT, client TEXT, seq INTEGER, PRIMARY KEY (key, client));
             INSERT INTO ui VALUES('freehand.drafts','{\"a\":\"saved\"}');
             INSERT INTO revisions VALUES('freehand.drafts'||char(31)||'b','other',10);",
        )?;
        drop(previous);
        let store = WorkbenchStateStore::open_at(path)?;
        let patch = json!({"freehand.drafts":{"a":"old","b":"deleted","c":"pending"}});
        store.replay_changes(patch.as_object().unwrap(), None, None, 0)?;
        let snap = store.snapshot_json();
        assert_eq!(
            serde_json::from_str::<Value>(snap["freehand.drafts"].as_str().unwrap())?,
            json!({"a":"saved","c":"pending"})
        );
        Ok(())
    }
}
