//! The session checkpoint owns these preimages until its commit receipt is durable. Never
//! hard-link user files: an editor could still have the original inode open for writing.
use super::*;
use std::io::Write;

const PLAN: &str = "worktree.json";

#[derive(Serialize, Deserialize)]
struct Plan {
    root: PathBuf,
    files: Vec<Change>,
}

#[derive(Serialize, Deserialize)]
struct Change {
    path: String,
    before: Option<State>,
    after: Option<State>,
}

#[derive(Serialize, Deserialize, PartialEq)]
struct State {
    hash: String,
    link: bool,
    mode: u32,
}

impl State {
    fn new(data: &[u8], link: bool, mode: u32) -> Self {
        Self {
            hash: hex::encode(Sha256::digest(data)),
            link,
            mode,
        }
    }

    fn read(path: &Path) -> Result<Option<Self>> {
        let meta = match fs::symlink_metadata(path) {
            Ok(m) => m,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        if meta.is_symlink() {
            return Ok(Some(Self::new(
                fs::read_link(path)?.as_os_str().as_encoded_bytes(),
                true,
                0,
            )));
        }
        anyhow::ensure!(
            meta.is_file() && meta.len() <= MAX_TURN_BYTES,
            "Not a snapshot file"
        );
        let mut options = fs::File::options();
        options.read(true);
        #[cfg(unix)]
        let mode = {
            use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
            meta.permissions().mode() & 0o777
        };
        #[cfg(not(unix))]
        let mode = 0;
        let file = options.open(path)?;
        anyhow::ensure!(file.metadata()?.is_file(), "Not a regular file");
        let mut digest = Sha256::new();
        let size = std::io::copy(&mut file.take(meta.len() + 1), &mut digest)?;
        anyhow::ensure!(size == meta.len(), "File changed during restore");
        Ok(Some(Self {
            hash: hex::encode(digest.finalize()),
            link: false,
            mode,
        }))
    }
}

fn replace(path: &Path, state: Option<&State>, data: &[u8]) -> Result<()> {
    let Some(state) = state else {
        fs::remove_file(path)?;
        return Ok(());
    };
    anyhow::ensure!(
        hex::encode(Sha256::digest(data)) == state.hash,
        "Damaged restore data"
    );
    let parent = path.parent().context("missing parent")?;
    fs::create_dir_all(parent)?;
    let mut tmp = tempfile::NamedTempFile::new_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::{
            ffi::OsStrExt,
            fs::{symlink, PermissionsExt},
        };
        if state.link {
            let temp = tmp.into_temp_path();
            fs::remove_file(&temp)?;
            symlink(std::ffi::OsStr::from_bytes(data), &temp)?;
            temp.persist(path)?;
            return Ok(());
        }
        tmp.as_file()
            .set_permissions(fs::Permissions::from_mode(state.mode & 0o777))?;
    }
    anyhow::ensure!(
        !state.link,
        "Cannot safely restore a symlink on this system"
    );
    tmp.write_all(data)?;
    tmp.as_file().sync_data()?;
    tmp.persist(path)?;
    Ok(())
}

fn blob(manager: &SnapshotManager, shadow: &Path, commit: &str, path: &str) -> Result<Vec<u8>> {
    manager
        .read_blob(shadow, commit, path)
        .context("Missing restore data")
}

fn target_data(manager: &SnapshotManager, shadow: &Path, step: &PlannedStep) -> Result<Vec<u8>> {
    match &step.target {
        PlannedTarget::Absent => Ok(Vec::new()),
        PlannedTarget::Commit { commit, .. } => blob(manager, shadow, commit, &step.path),
        PlannedTarget::Merged(data) => Ok(data.clone()),
    }
}

pub(super) fn apply(
    manager: &SnapshotManager,
    shadow: &Path,
    pending: &Path,
    now: &str,
    steps: &[PlannedStep],
) -> Result<Vec<UndoFileAction>> {
    let plan = stage(manager, shadow, pending, now, steps)?;
    plan.apply(manager, shadow, steps)
}

fn stage(
    manager: &SnapshotManager,
    shadow: &Path,
    pending: &Path,
    now: &str,
    steps: &[PlannedStep],
) -> Result<Plan> {
    let mut plan = Plan {
        root: manager.workdir.clone(),
        files: Vec::new(),
    };
    for (i, step) in steps.iter().enumerate() {
        validate_safe_rel_path(&plan.root, &step.path)?;
        let before = State::read(&plan.root.join(&step.path))?;
        anyhow::ensure!(
            before.is_some() == step.original.is_some(),
            "File changed during restore: {}",
            step.path
        );
        if let (Some(state), Some(entry)) = (&before, &step.original) {
            let data = blob(manager, shadow, now, &step.path)?;
            anyhow::ensure!(
                state.hash == hex::encode(Sha256::digest(&data))
                    && state.link == entry.starts_with("120000 ")
                    && (!cfg!(unix) || (state.mode & 0o100 != 0) == entry.starts_with("100755 ")),
                "File changed during restore: {}",
                step.path
            );
            let copy = pending.join(format!("original-{i}"));
            write_atomic_0600(&copy, &data)?;
            fs::File::open(copy)?.sync_data()?;
        }
        let after = match &step.target {
            PlannedTarget::Absent => None,
            PlannedTarget::Commit { oid, .. } => {
                let data = target_data(manager, shadow, step)?;
                let link = oid.starts_with("120000 ");
                let mode = if link || !cfg!(unix) {
                    0
                } else {
                    let base = before
                        .as_ref()
                        .filter(|s| !s.link)
                        .map_or(0o644, |s| s.mode);
                    if oid.starts_with("100755 ") {
                        base | ((base & 0o444) >> 2)
                    } else {
                        base & !0o111
                    }
                };
                Some(State::new(&data, link, mode))
            }
            PlannedTarget::Merged(data) => Some(State::new(
                data,
                false,
                before.as_ref().context("Missing merge base")?.mode,
            )),
        };
        plan.files.push(Change {
            path: step.path.clone(),
            before,
            after,
        });
    }
    write_atomic_0600(&pending.join(PLAN), &serde_json::to_vec(&plan)?)?;
    fs::File::open(pending.join(PLAN))?.sync_data()?;
    Ok(plan)
}

impl Plan {
    fn apply(
        &self,
        manager: &SnapshotManager,
        shadow: &Path,
        steps: &[PlannedStep],
    ) -> Result<Vec<UndoFileAction>> {
        let mut actions = Vec::new();
        for (file, step) in self.files.iter().zip(steps) {
            validate_safe_rel_path(&self.root, &file.path)?;
            let path = self.root.join(&file.path);
            anyhow::ensure!(
                State::read(&path)? == file.before,
                "File changed during restore: {}",
                file.path
            );
            if file.after.is_none() {
                manager.remove_file_and_empty_parents(&file.path)?;
            } else {
                replace(
                    &path,
                    file.after.as_ref(),
                    &target_data(manager, shadow, step)?,
                )?;
            }
            let status = match step.target {
                PlannedTarget::Absent => "D",
                PlannedTarget::Merged(_) => "K",
                _ if file.before.is_some() => "M",
                _ => "A",
            };
            actions.push(UndoFileAction {
                path: file.path.clone(),
                status: status.into(),
            });
        }
        Ok(actions)
    }
}

pub(crate) fn recover(dir: &Path, pending: &Path, locked: bool) -> Result<()> {
    let Some(plan) = read_optional_json::<Plan>(&pending.join(PLAN))? else {
        return Ok(());
    };
    let session = crate::session::SessionHandle::load_dir(dir)?;
    let manager = SnapshotManager::new(Path::new(&session.config.workdir), dir, &session.id);
    anyhow::ensure!(
        manager.workdir == plan.root && plan.root.is_absolute() && manager.shadow_git.is_some(),
        "Work folder changed"
    );
    let _guard = (!locked).then(|| manager.lock_store()).transpose()?;
    let mut failure = None;
    for (i, file) in plan.files.iter().enumerate().rev() {
        if let Err(e) = rollback_file(&plan.root, pending, i, file) {
            // A concurrent edit must not prevent restoring the other, unaffected files.
            failure.get_or_insert_with(|| e.context(format!("Cannot restore {}", file.path)));
        }
    }
    failure.map_or(Ok(()), Err)
}

fn rollback_file(root: &Path, pending: &Path, i: usize, file: &Change) -> Result<()> {
    validate_safe_rel_path(root, &file.path)?;
    let path = root.join(&file.path);
    let actual = State::read(&path)?;
    if actual == file.before {
        return Ok(());
    }
    anyhow::ensure!(
        actual == file.after,
        "File changed since the interrupted restore: {}",
        file.path
    );
    let bytes = if file.before.is_some() {
        let backup = pending.join(format!("original-{i}"));
        anyhow::ensure!(fs::symlink_metadata(&backup)?.is_file(), "Invalid backup");
        fs::read(backup)?
    } else {
        Vec::new()
    };
    replace(&path, file.before.as_ref(), &bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{lock_session, SessionHandle};

    #[tokio::test]
    async fn interrupted_multi_file_restore_only_reverts_applied_changes() -> Result<()> {
        let _env = crate::tests::env_lock().lock().await;
        for fault in ["interrupted", "out of space", "external edit"] {
            let tmp = tempfile::tempdir()?;
            let dir = tmp.path().join("chat");
            let root = tmp.path().join("project");
            std::env::set_var("FREEHAND_HOME", tmp.path().join("home"));
            fs::create_dir(&dir)?;
            fs::create_dir(&root)?;
            fs::write(
                dir.join("config.json"),
                serde_json::json!({"workdir":root}).to_string(),
            )?;
            fs::write(dir.join("messages.json"), "original")?;
            let store = SnapshotManager::new(&root, &dir, "chat");
            let lock = lock_session(&dir)?;
            let first = root.join("a");
            let second = root.join("b");
            let third = root.join("c");
            fs::write(&second, "old")?;
            fs::write(&third, "deleted")?;
            store.checkpoint("edit")?;
            fs::write(&first, "created")?;
            fs::write(&second, "changed")?;
            fs::remove_file(&third)?;
            store.finish_checkpoint()?;
            let plan = store.plan_locked(None, None, None)?;
            let mut cp = Checkpoint::begin(&dir)?;
            cp.store = Some(plan.guard);
            let pending = cp.pending_dir();
            write_atomic_0600(&dir.join("messages.json"), b"rewound")?;
            let staged = stage(
                &store,
                &plan.shadow,
                &pending,
                &plan.now_commit,
                &plan.steps,
            )?;
            staged.apply(&store, &plan.shadow, &plan.steps[..2])?;
            assert!(!first.exists() && !third.exists());
            assert_eq!(fs::read_to_string(&second)?, "old");
            if fault == "out of space" {
                let error = std::io::Error::from(std::io::ErrorKind::StorageFull);
                assert!(cp.abort(error.into()).is::<std::io::Error>());
                assert!(!pending.exists());
            } else {
                cp.interrupt();
            }
            drop(lock);
            if fault == "external edit" {
                fs::write(&second, "newer edit")?;
                let err = SessionHandle::open_dir(&dir).unwrap_err();
                assert!(err.to_string().contains(&pending.display().to_string()));
                assert_eq!(fs::read_to_string(&second)?, "newer edit");
                assert_eq!(fs::read_to_string(&first)?, "created");
                assert!(pending.join("original-1").exists());
                fs::write(&second, "old")?;
            }
            SessionHandle::open_dir(&dir)?;
            assert_eq!(fs::read_to_string(&first)?, "created");
            assert_eq!(fs::read_to_string(&second)?, "changed");
            assert!(!third.exists());
            assert_eq!(fs::read_to_string(dir.join("messages.json"))?, "original");
            assert!(!pending.exists());
        }
        Ok(())
    }
}
