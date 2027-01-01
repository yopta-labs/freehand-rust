//! The Git repository belongs to the folder, not the chat. Reconcile all roots under the
//! writer lock before releasing any pins, including pins created by older Freehand versions.
use super::*;
use crate::stats_gc::{compute_dir_or_file_bytes, list_gc_dirs};
use std::collections::BTreeSet;

pub(super) const MAX_CHECKPOINTS: usize = 100;
const DAY: f64 = 86400.;
const RETENTION: f64 = 30. * DAY;
const PIN: &str = "refs/freehand/";

pub(super) fn retain(entries: &mut Vec<SnapshotEntry>, now: f64) {
    let last = entries
        .iter()
        .map(|e| e.end_time.unwrap_or(e.time))
        .fold(0., f64::max);
    if last > 0. && last < now - RETENTION {
        entries.clear();
    } else if entries.len() > MAX_CHECKPOINTS {
        entries.drain(..entries.len() - MAX_CHECKPOINTS);
    }
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.is_symlink() => bail!("linked snapshot metadata: {}", path.display()),
        Ok(_) => Ok(true),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err.into()),
    }
}

fn sessions(home: &Path) -> Result<Vec<(PathBuf, bool)>> {
    let mut dirs = Vec::new();
    for (root, trash) in [("sessions", false), ("trash", true)] {
        for dir in list_gc_dirs(&home.join(root))? {
            dirs.push((dir, trash));
        }
    }
    dirs.sort_unstable();
    Ok(dirs)
}

fn live_roots(home: &Path, workdir: &Path, now: f64) -> Result<BTreeSet<String>> {
    let mut roots = BTreeSet::new();
    let dirs = sessions(home)?;
    for (session, trash) in &dirs {
        let index = session.join("snapshots.json");
        let state = session.join(".state");
        let backup = state.join("overwritten_backup.json");
        let has_backup = exists(&state)? && exists(&backup)?;
        let has_index = exists(&index)?;
        let restore_pending = exists(&state)?
            && exists(&state.join("pending-input"))?
            && exists(&state.join("pending-input/worktree.json"))?;
        if !has_index && !has_backup && !restore_pending {
            continue;
        }
        if exists(&session.join("snapshots.git"))? && exists(&session.join("snapshots.git/HEAD"))? {
            continue;
        }
        let config = session.join("config.json");
        anyhow::ensure!(exists(&config)?, "missing snapshot owner");
        #[derive(Deserialize)]
        struct Owner {
            workdir: PathBuf,
        }
        let owner: Owner = serde_json::from_slice(&fs::read(config)?)?;
        anyhow::ensure!(owner.workdir.is_absolute(), "unknown snapshot owner");
        let folder = match fs::canonicalize(&owner.workdir) {
            Ok(folder) => folder,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => owner.workdir,
            Err(e) => return Err(e.into()),
        };
        if folder != workdir {
            continue;
        }
        // An interrupted rewind may still need the old snapshot index and Put Back roots.
        anyhow::ensure!(!restore_pending, "File restore pending");
        if has_index {
            let mut entries: Vec<SnapshotEntry> = serde_json::from_slice(&fs::read(index)?)?;
            if !trash {
                retain(&mut entries, now);
            }
            for entry in entries {
                roots.insert(entry.commit);
                roots.extend(entry.end);
            }
        }
        // Force-undo removes checkpoints from snapshots.json. Put Back still needs both trees.
        if has_backup {
            let saved: OverwrittenBackup = serde_json::from_slice(&fs::read(backup)?)?;
            roots.insert(saved.before_commit);
            roots.extend(saved.restored_commit);
        }
    }
    anyhow::ensure!(dirs == sessions(home)?, "sessions moved during cleanup");
    anyhow::ensure!(
        roots
            .iter()
            .all(|oid| matches!(oid.len(), 40 | 64) && oid.bytes().all(|b| b.is_ascii_hexdigit())),
        "invalid snapshot identifier"
    );
    Ok(roots)
}

fn older_than(path: &Path, cutoff: f64) -> bool {
    fs::symlink_metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .is_some_and(|age| age.as_secs_f64() < cutoff)
}

fn stale_files(repo: &Path, cutoff: f64, idle: bool) -> Result<Vec<PathBuf>> {
    let mut stale = Vec::new();
    for child in fs::read_dir(repo)? {
        let child = child?;
        let name = child.file_name();
        let name = name.to_string_lossy();
        let stage = name.strip_prefix("stage-").is_some_and(|suffix| {
            suffix.len() == 6 && suffix.bytes().all(|c| c.is_ascii_alphanumeric())
        }) && child.file_type()?.is_dir();
        let cache = idle && name == "index" && child.file_type()?.is_file();
        if (stage || cache) && older_than(&child.path(), cutoff) {
            stale.push(child.path());
        }
    }
    for dir in fs::read_dir(repo.join("objects"))? {
        let dir = dir?;
        let name = dir.file_name();
        let name = name.to_string_lossy();
        if !dir.file_type()?.is_dir()
            || name.len() != 2
            || !name.bytes().all(|c| c.is_ascii_hexdigit())
        {
            continue;
        }
        for obj in fs::read_dir(dir.path())? {
            let obj = obj?;
            if obj.file_name().to_string_lossy().starts_with("tmp_obj_")
                && obj.file_type()?.is_file()
                && older_than(&obj.path(), cutoff)
            {
                stale.push(obj.path());
            }
        }
    }
    Ok(stale)
}

#[derive(Default)]
pub(crate) struct Report {
    pub changes: usize,
    pub bytes: u64,
    pub compacted: bool,
    // Keep out writers until the CLI finishes removing an orphan.
    pub orphan_lock: Option<fs::File>,
}

pub(crate) fn maintain(repo: &Path, dry: bool, now: f64) -> Result<Report> {
    let root = repo.parent().context("missing storage root")?;
    let home = root.parent().context("missing home")?;
    anyhow::ensure!(
        root.ends_with("snapshots") && exists(root)? && exists(repo)?,
        "unexpected store"
    );
    for name in [
        "workdir",
        "HEAD",
        "objects",
        "refs",
        "config",
        "freehand.lock",
    ] {
        anyhow::ensure!(exists(&repo.join(name))?, "incomplete storage directory");
    }
    let workdir = PathBuf::from(fs::read_to_string(repo.join("workdir"))?);
    anyhow::ensure!(
        workdir.is_absolute() && root.join(store_name(&workdir)) == repo,
        "unrecognized store"
    );
    for path in [
        "index",
        "objects/pack",
        "refs/freehand",
        "logs",
        "packed-refs",
    ] {
        exists(&repo.join(path))?;
    }
    let lock = fs::File::options()
        .read(true)
        .write(true)
        .open(repo.join("freehand.lock"))?;
    lock.try_lock().context("snapshot store busy")?;
    let mut live = live_roots(home, &workdir, now)?;
    if !workdir.try_exists()? {
        return Ok(Report {
            orphan_lock: live.is_empty().then_some(lock),
            ..Default::default()
        });
    }
    anyhow::ensure!(
        fs::canonicalize(&workdir)? == workdir,
        "project path changed"
    );
    let store = SnapshotManager {
        workdir,
        session_dir: PathBuf::new(),
        session_id: String::new(),
        shadow_git: Some(repo.into()),
        disabled_reason: None,
    };
    let cutoff = now - DAY;
    let stale = stale_files(repo, cutoff, live.is_empty())?;
    let mut report = Report {
        changes: stale.len(),
        ..Default::default()
    };
    let mut updates = String::new();
    let symbolic = store
        .git_cmd(repo)
        .args(["symbolic-ref", "-q", "HEAD"])
        .output()?;
    let head = String::from_utf8(symbolic.stdout)?;
    let refs = store.run_git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(committerdate:unix) %(committeremail:trim)",
            PIN,
            "refs/heads/",
        ],
    )?;
    for line in std::str::from_utf8(&refs)?.lines() {
        let mut fields = line.split_whitespace();
        let name = fields.next().context("missing reference")?;
        let oid = fields.next().context("missing object")?;
        let stamp: f64 = fields.next().context("missing commit time")?.parse()?;
        let owner = fields.next();
        let pin = name.strip_prefix(PIN) == Some(oid);
        if pin && live.remove(oid) {
            continue;
        }
        // Only migrate a Freehand-created branch, never a detached HEAD or another branch.
        let legacy = name.starts_with("refs/heads/")
            && name == head.trim()
            && owner == Some("freehand@localhost");
        if (pin || legacy) && stamp < cutoff {
            updates.push_str(&format!("delete {name}\0{oid}\0"));
            report.changes += 1;
        }
    }
    if dry {
        report.bytes = stale.iter().map(|p| compute_dir_or_file_bytes(p)).sum();
        return Ok(report);
    }
    let before = compute_dir_or_file_bytes(repo);
    for oid in live {
        updates.push_str(&format!("create {PIN}{oid}\0{oid}\0"));
    }
    if !updates.is_empty() {
        // Removing the old chain and protecting every surviving legacy anchor must be atomic.
        store.git_input(repo, &["update-ref", "--stdin", "-z"], updates.as_bytes())?;
    }
    for path in stale {
        if fs::symlink_metadata(&path)?.is_dir() {
            fs::remove_dir_all(path)?;
        } else {
            fs::remove_file(path)?;
        }
    }
    if disk_free_bytes(repo)? > MIN_FREE_BYTES + MAX_TURN_BYTES {
        store.run_git(
            repo,
            &[
                "-c",
                "pack.threads=2",
                "-c",
                "pack.windowMemory=64m",
                "gc",
                "--quiet",
                "--prune=1.day.ago",
            ],
        )?;
        report.compacted = true;
    }
    report.bytes = before.saturating_sub(compute_dir_or_file_bytes(repo));
    Ok(report)
}

pub(super) fn schedule(repo: &Path) {
    let Some(root) = repo.parent().filter(|p| p.ends_with("snapshots")) else {
        return;
    };
    let marker = root.join(".last-maintenance");
    let now = now_f64();
    if !matches!(exists(root), Ok(true)) {
        return;
    }
    match exists(&marker) {
        Ok(false) => (),
        Ok(true) if older_than(&marker, now - DAY) => (),
        _ => return,
    }
    if write_atomic_0600(&marker, b"").is_err() {
        return;
    }
    let root = root.to_owned();
    let _ = std::thread::Builder::new()
        .name("snapshot-gc".into())
        .spawn(move || {
            let Ok(dirs) = fs::read_dir(root) else { return };
            for dir in dirs.flatten() {
                if dir.file_type().is_ok_and(|t| t.is_dir())
                    && older_than(&dir.path().join("workdir"), now - DAY)
                {
                    let _ = maintain(&dir.path(), false, now);
                }
            }
        });
}
