use super::*;
use crate::tests::env_lock;

fn fixture() -> Result<(tempfile::TempDir, SnapshotManager)> {
    let tmp = tempfile::tempdir()?;
    let root = fs::canonicalize(tmp.path())?;
    std::env::set_var("FREEHAND_HOME", root.join("home"));
    let work = root.join("project");
    fs::create_dir(&work)?;
    let snaps = session(&work, "first")?;
    Ok((tmp, snaps))
}

fn session(work: &Path, id: &str) -> Result<SnapshotManager> {
    let session = freehand_home().join("sessions").join(id);
    fs::create_dir_all(&session)?;
    fs::write(
        session.join("config.json"),
        serde_json::to_vec(&serde_json::json!({"workdir":work}))?,
    )?;
    Ok(SnapshotManager::new(work, &session, id))
}

fn git(dir: &Path, args: &[&str]) -> Result<String> {
    let out = project_git(dir)
        .args([
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()?;
    anyhow::ensure!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(String::from_utf8(out.stdout)?.trim().to_owned())
}

fn sized(path: &Path, bytes: u64) -> Result<()> {
    fs::File::create(path)?.set_len(bytes)?;
    Ok(())
}

#[tokio::test]
async fn bounded_files_reconsider_legacy_exclusions_and_ignore_partial_downloads() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let shadow = s.ensure_repo()?;
    let exclude = shadow.join("info/exclude");
    fs::write(
        &exclude,
        format!(
            "# local\n{}/data\n/private\n",
            fs::read_to_string(&exclude)?
        ),
    )?;
    fs::write(s.workdir.join(".gitignore"), "private\n")?;
    for name in ["private", "one.part", "two.CRDownload", "three.download"] {
        fs::write(s.workdir.join(name), "partial")?;
    }
    sized(&s.workdir.join("data"), 10 * MIB)?;
    sized(&s.workdir.join("large"), 10 * MIB + 1)?;
    let before = s.checkpoint("initial")?.unwrap();
    assert!(fs::read_to_string(exclude)?.starts_with("# local\n"));
    let paths = s.run_git(&shadow, &["ls-tree", "--name-only", &before.commit])?;
    assert_eq!(paths, b".gitignore\ndata\n");
    fs::write(s.workdir.join("data"), "changed")?;
    fs::write(s.workdir.join("large"), "small again")?;
    s.finish_checkpoint()?;
    assert_eq!(s.diff_commits(None, None)?.files.len(), 1);
    s.undo(true)?;
    assert_eq!(fs::metadata(s.workdir.join("data"))?.len(), 10 * MIB);
    assert_eq!(fs::read_to_string(s.workdir.join("large"))?, "small again");
    Ok(())
}

#[tokio::test]
async fn growth_is_not_deletion_or_permission_to_overwrite_a_file() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    for name in ["during", "later", "note"] {
        fs::write(s.workdir.join(name), "original")?;
    }
    s.checkpoint("grow")?;
    sized(&s.workdir.join("during"), 10 * MIB + 1)?;
    for name in ["later", "note"] {
        fs::write(s.workdir.join(name), "edited")?;
    }
    let (_, end) = s.finish_checkpoint()?.unwrap();
    let diff = s.diff_commits(None, None)?;
    assert_eq!(diff.files.len(), 2);
    assert!(!diff.patch.contains("during"));
    assert!(s
        .read_blob(s.shadow_git.as_ref().unwrap(), &end, "during")
        .is_none());
    sized(&s.workdir.join("later"), 10 * MIB + 2)?;
    assert!(s
        .revert_specific_files(&["later".into(), "during".into()])?
        .files
        .is_empty());
    assert_eq!(s.undo(true)?.files.len(), 1);
    assert_eq!(fs::read_to_string(s.workdir.join("note"))?, "original");
    for name in ["during", "later"] {
        assert!(fs::metadata(s.workdir.join(name))?.len() > 10 * MIB);
    }
    Ok(())
}

#[tokio::test]
async fn budget_shared_across_boundaries_and_partial_checkpoints_cannot_restore() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    for i in 0..10 {
        sized(&s.workdir.join(format!("data{i}")), 10 * MIB)?;
    }
    let file = s.workdir.join("note");
    fs::write(&file, "too much")?;
    assert!(s
        .checkpoint("over")
        .unwrap_err()
        .to_string()
        .contains("budget"));
    assert!(s.load_entries().is_empty());
    fs::remove_file(&file)?;
    let before = s.checkpoint("at limit")?.unwrap();
    assert_eq!(before.bytes, MAX_TURN_BYTES);
    fs::write(&file, "edit")?;
    assert!(s
        .finish_checkpoint()
        .unwrap_err()
        .to_string()
        .contains("budget"));
    assert!(s.undo(true).is_err());
    assert_eq!(fs::read_to_string(&file)?, "edit");
    assert_eq!(s.checkpoint("retry")?.unwrap().bytes, 4);
    s.finish_checkpoint()?;
    Ok(())
}

#[tokio::test]
async fn borrowed_baseline_respects_scope_ignores_and_leaves_project_index_unchanged() -> Result<()>
{
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let dir = s.workdir.join("sub");
    fs::create_dir(&dir)?;
    git(&s.workdir, &["init", "-q"])?;
    fs::write(s.workdir.join("outside"), "not here")?;
    for name in ["kept", "changed", "ignored", "file.download"] {
        fs::write(dir.join(name), "original")?;
    }
    sized(&dir.join("huge"), 11 * MIB)?;
    git(&s.workdir, &["add", "."])?;
    git(&s.workdir, &["commit", "-qm", "base"])?;
    let index = s.workdir.join(".git/index");
    let previous = fs::read(&index)?;
    let sub = session(&dir, "subfolder")?;
    fs::write(dir.join(".gitignore"), "ignored\n")?;
    fs::write(dir.join("changed"), "new")?;
    let before = sub.checkpoint("initial")?.unwrap();
    assert_eq!(before.bytes, 11);
    let paths = sub.run_git(
        sub.shadow_git.as_ref().unwrap(),
        &["ls-tree", "--name-only", &before.commit],
    )?;
    assert_eq!(paths, b".gitignore\nchanged\nkept\n");
    assert_eq!(fs::read(index)?, previous);
    Ok(())
}

#[tokio::test]
async fn nested_repositories_block_the_entire_plan_but_not_unrelated_selected_files() -> Result<()>
{
    let _guard = env_lock().lock().await;
    for gitfile in [false, true] {
        let (tmp, s) = fixture()?;
        let inner = s.workdir.join("inner");
        fs::create_dir(&inner)?;
        if gitfile {
            git(
                &inner,
                &[
                    "init",
                    "-q",
                    "--separate-git-dir",
                    tmp.path().join("external").to_str().unwrap(),
                ],
            )?;
        } else {
            git(&inner, &["init", "-q"])?;
        }
        git(&inner, &["commit", "--allow-empty", "-qm", "initial"])?;
        let note = s.workdir.join("a");
        fs::write(&note, "before")?;
        let before = s.checkpoint("edit both")?.unwrap();
        fs::write(&note, "after")?;
        git(&inner, &["commit", "--allow-empty", "-qm", "local"])?;
        fs::write(inner.join("draft"), "unsaved")?;
        let head = git(&inner, &["rev-parse", "HEAD"])?;
        s.finish_checkpoint()?;
        assert!(s.rewind_preview_commit(&before.commit).is_err());
        for force in [false, true] {
            assert!(s
                .undo(force)
                .unwrap_err()
                .to_string()
                .contains("nested Git repository"));
            assert_eq!(fs::read_to_string(&note)?, "after");
        }
        s.revert_specific_files(&["a".into()])?;
        assert_eq!(fs::read_to_string(&note)?, "before");
        assert_eq!(git(&inner, &["rev-parse", "HEAD"])?, head);
        assert_eq!(fs::read_to_string(inner.join("draft"))?, "unsaved");
    }
    Ok(())
}

#[tokio::test]
async fn uncommitted_nested_repo_and_private_store_do_not_disable_outer_undo() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, outer) = fixture()?;
    let private = outer.workdir.join("private");
    std::env::set_var("FREEHAND_HOME", &private);
    let s = session(&outer.workdir, "private")?;
    let inner = s.workdir.join("unborn");
    fs::create_dir(&inner)?;
    git(&inner, &["init", "-q"])?;
    fs::write(private.join("internal"), "never stage")?;
    let cp = s.checkpoint("outer")?.unwrap();
    let paths = s.run_git(
        s.shadow_git.as_ref().unwrap(),
        &["ls-tree", "-r", &cp.commit],
    )?;
    assert!(paths.is_empty());
    fs::write(inner.join("draft"), "keep")?;
    fs::write(s.workdir.join("added"), "outer")?;
    s.finish_checkpoint()?;
    assert_eq!(s.undo(false)?.files.len(), 1);
    assert!(inner.join("draft").exists() && private.join("internal").exists());
    assert!(!s.workdir.join("added").exists());
    Ok(())
}

#[tokio::test]
async fn large_text_patches_are_capped_even_inside_a_multibyte_character() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    s.checkpoint("large diff")?;
    fs::write(s.workdir.join("notes.md"), "пример\n".repeat(200_000))?;
    s.finish_checkpoint()?;
    let report = s.diff_commits(None, None)?;
    assert!(report.cut && report.patch.len() <= 200_000);
    assert_eq!(report.files[0].added, 200_000);
    Ok(())
}

#[tokio::test]
async fn protect_old_child_paths_when_a_folder_becomes_a_repo_after_the_turn() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let folder = s.workdir.join("folder");
    let path = folder.join("child");
    fs::create_dir(&folder)?;
    fs::write(&path, "original")?;
    s.checkpoint("edit")?;
    fs::write(&path, "agent")?;
    s.finish_checkpoint()?;
    git(&folder, &["init", "-q"])?;
    assert!(s.undo(true).is_err());
    assert!(s.revert_specific_files(&["folder/child".into()]).is_err());
    assert_eq!(fs::read_to_string(path)?, "agent");
    Ok(())
}

const DAY: f64 = 86_400.;

fn age(path: &Path) -> Result<()> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.access_mode(0x100); // FILE_WRITE_ATTRIBUTES; Git objects are read-only.
    }
    options
        .open(path)?
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(32 * 86_400))?;
    Ok(())
}

fn pinned(s: &SnapshotManager, oid: &str) -> bool {
    s.run_git(
        s.shadow_git.as_ref().unwrap(),
        &["rev-parse", "--verify", &format!("refs/freehand/{oid}")],
    )
    .is_ok()
}

#[tokio::test]
async fn bounded_idle_history_keeps_live_fork_and_expired_indices_cannot_reappear() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let file = s.workdir.join("notes");
    fs::write(&file, "base")?;
    let first = s.checkpoint("edit")?.unwrap();
    fs::write(&file, "new")?;
    s.finish_checkpoint()?;
    let other = session(&s.workdir, "fork")?;
    fs::copy(s.snapshots_json_path(), other.snapshots_json_path())?;
    let mut old = s.load_entries();
    old[0].time -= 32. * DAY;
    old[0].end_time = Some(now_f64() - 31. * DAY);
    s.save_entries(&old)?;
    assert!(s.load_entries().is_empty());
    assert!(s.rewind_preview_commit(&first.commit).is_err());
    let repo = s.shadow_git.as_ref().unwrap();
    maintenance::maintain(repo, false, now_f64() + 2. * DAY)?;
    assert!(pinned(&s, &first.commit));
    // Maintenance keeps old shared objects alive, but cannot confer authority to undo the parent.
    assert!(other.undo(false).is_err());
    assert!(other.rewind_code_to(&first.commit, true).is_err());
    assert_eq!(fs::read_to_string(&file)?, "new");
    other.checkpoint("edit in fork")?;
    fs::write(&file, "fork edit")?;
    other.finish_checkpoint()?;
    other.undo(false)?;
    assert_eq!(fs::read_to_string(&file)?, "new");
    let second = s.checkpoint("second")?.unwrap();
    assert_eq!(s.load_entries().len(), 1);
    let mut entries = vec![old[0].clone(); 102];
    for (i, entry) in entries.iter_mut().enumerate() {
        entry.label = i.to_string();
    }
    entries.push(second);
    s.save_entries(&entries)?;
    let saved: Vec<SnapshotEntry> = read_optional_json(&s.snapshots_json_path())?.unwrap();
    assert_eq!(saved.len(), 100);
    assert_eq!(s.load_entries()[0].label, "3");
    assert_eq!(s.load_entries()[99].label, "second");
    Ok(())
}

#[tokio::test]
async fn gc_reclaims_real_unreachable_blobs_without_removing_shared_objects() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let path = s.workdir.join("item");
    fs::write(&path, "old data")?;
    let old = s.checkpoint("same")?.unwrap();
    let repo = s.shadow_git.as_ref().unwrap();
    let blob =
        String::from_utf8(s.run_git(repo, &["rev-parse", &format!("{}:item", old.commit)])?)?;
    for dir in fs::read_dir(repo.join("objects"))? {
        let dir = dir?;
        if dir.file_name().len() == 2 {
            for object in fs::read_dir(dir.path())? {
                age(&object?.path())?;
            }
        }
    }
    s.save_entries(&[])?;
    let other = session(&s.workdir, "second")?;
    fs::write(&path, "live data")?;
    let live = other.checkpoint("same")?.unwrap();
    let later = now_f64() + 2. * DAY;
    let dry = maintenance::maintain(repo, true, later)?;
    assert_eq!(dry.changes, 1);
    assert!(pinned(&s, &old.commit));
    let report = maintenance::maintain(repo, false, later)?;
    assert!(report.compacted);
    assert!(!pinned(&s, &old.commit));
    assert!(s.run_git(repo, &["cat-file", "-t", blob.trim()]).is_err());
    assert!(pinned(&other, &live.commit));
    assert_eq!(
        other.read_blob(repo, &live.commit, "item").unwrap(),
        b"live data"
    );
    assert_eq!(fs::read_to_string(path)?, "live data");
    Ok(())
}

#[tokio::test]
async fn gc_preserves_trash_and_fails_closed_for_busy_or_corrupt_history() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let before = s.checkpoint("initial")?.unwrap();
    let repo = s.shadow_git.as_ref().unwrap();
    let future = now_f64() + 32. * DAY;
    let guard = s.lock_store()?;
    assert!(maintenance::maintain(repo, false, future).is_err());
    drop(guard);
    crate::session::trash_session("first")?;
    maintenance::maintain(repo, false, future)?;
    assert!(pinned(&s, &before.commit));
    crate::session::restore_trashed_session("first")?;
    fs::write(s.snapshots_json_path(), "[broken")?;
    assert!(maintenance::maintain(repo, false, future).is_err());
    assert!(pinned(&s, &before.commit));
    Ok(())
}

#[tokio::test]
async fn forced_undo_backup_survives_maintenance_without_any_session_checkpoints() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let repo = s.shadow_git.as_ref().unwrap();
    let file = s.workdir.join("file");
    fs::write(&file, "base")?;
    s.checkpoint("edit")?;
    fs::write(&file, "agent")?;
    s.finish_checkpoint()?;
    fs::write(&file, "manual")?;
    s.undo(true)?;
    assert!(s.load_entries().is_empty());
    let other = session(&s.workdir, "fork")?;
    fs::create_dir_all(other.session_dir.join(".state"))?;
    fs::copy(s.overwritten_backup_path(), other.overwritten_backup_path())?;
    assert!(other.put_back().is_err());
    assert_eq!(fs::read_to_string(&file)?, "base");
    fs::remove_file(other.overwritten_backup_path())?;
    let backup: OverwrittenBackup = read_optional_json(&s.overwritten_backup_path())?.unwrap();
    maintenance::maintain(repo, false, now_f64() + 32. * DAY)?;
    assert!(pinned(&s, &backup.before_commit));
    assert!(pinned(&s, backup.restored_commit.as_deref().unwrap()));
    s.put_back()?;
    assert_eq!(fs::read_to_string(file)?, "manual");
    Ok(())
}

#[tokio::test]
async fn legacy_branch_is_released_only_after_pinning_live_history() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let repo = s.shadow_git.as_ref().unwrap();
    fs::write(s.workdir.join("note"), "keep")?;
    let before = s.checkpoint("legacy")?.unwrap();
    s.run_git(repo, &["update-ref", "HEAD", &before.commit])?;
    s.run_git(
        repo,
        &[
            "update-ref",
            "-d",
            &format!("refs/freehand/{}", before.commit),
        ],
    )?;
    s.run_git(repo, &["commit", "--allow-empty", "-qm", "legacy tip"])?;
    let later = now_f64() + 2. * DAY;
    let mut invalid = before.clone();
    invalid.commit = "a".repeat(40);
    s.save_entries(&[invalid])?;
    assert!(maintenance::maintain(repo, false, later).is_err());
    assert!(s.run_git(repo, &["rev-parse", "--verify", "HEAD"]).is_ok());
    s.save_entries(std::slice::from_ref(&before))?;
    maintenance::maintain(repo, false, later)?;
    assert!(s.run_git(repo, &["rev-parse", "--verify", "HEAD"]).is_err());
    assert!(pinned(&s, &before.commit));
    assert_eq!(s.read_blob(repo, &before.commit, "note").unwrap(), b"keep");
    Ok(())
}

#[tokio::test]
async fn cli_gc_dry_run_does_not_change_objects_or_the_project_index() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    git(&s.workdir, &["init", "-q"])?;
    fs::write(s.workdir.join("file"), "kept")?;
    git(&s.workdir, &["add", "file"])?;
    let index = s.workdir.join(".git/index");
    let expected = fs::read(&index)?;
    s.checkpoint("initial")?;
    let repo = s.shadow_git.as_ref().unwrap();
    let dir = repo.join("objects/ff");
    fs::create_dir_all(&dir)?;
    let stale = dir.join("tmp_obj_123456");
    let new = dir.join("tmp_obj_new123");
    let other = dir.join("unrelated");
    for path in [&stale, &new, &other] {
        fs::write(path, "keep")?;
    }
    age(&stale)?;
    age(&other)?;
    let dry = crate::stats_gc::run_garbage_collection(7, true);
    assert_eq!(dry.freed_bytes, 4);
    assert!(stale.exists() && new.exists() && other.exists());
    let report = crate::stats_gc::run_garbage_collection(7, false);
    assert_eq!(report.git_gc_repos, 1, "{:?}", report.summary_lines);
    assert!(!stale.exists() && new.exists() && other.exists());
    assert_eq!(fs::read(index)?, expected);
    Ok(())
}

#[tokio::test]
async fn expired_pins_lose_their_index_root_and_old_staging_files_only() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let repo = s.shadow_git.as_ref().unwrap();
    let first = s.checkpoint("initial")?.unwrap();
    let second = s.checkpoint("initial")?.unwrap();
    assert_ne!(first.commit, second.commit);
    let stage = repo.join("stage-Z1Q21Z");
    let other = repo.join("stage-unknown");
    fs::create_dir(&stage)?;
    fs::create_dir(&other)?;
    let later = now_f64() + DAY * 32.;
    maintenance::maintain(repo, true, later)?;
    assert!(stage.exists() && repo.join("index").exists() && pinned(&s, &first.commit));
    maintenance::maintain(repo, false, later)?;
    assert!(!stage.exists() && !repo.join("index").exists());
    assert!(!pinned(&s, &first.commit) && !pinned(&s, &second.commit));
    assert!(other.exists());
    Ok(())
}

#[cfg(unix)]
#[tokio::test]
async fn gc_never_follows_linked_session_metadata_or_manages_a_projects_dot_git() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    git(&s.workdir, &["init", "-q"])?;
    let cp = s.checkpoint("edit")?.unwrap();
    let repo = s.shadow_git.as_ref().unwrap();
    let outside = s.session_dir.join("other");
    fs::rename(s.snapshots_json_path(), &outside)?;
    std::os::unix::fs::symlink(&outside, s.snapshots_json_path())?;
    let later = now_f64() + DAY * 32.;
    assert!(maintenance::maintain(repo, false, later).is_err());
    assert!(maintenance::maintain(&s.workdir.join(".git"), false, later).is_err());
    assert!(pinned(&s, &cp.commit));
    Ok(())
}

#[tokio::test]
async fn failed_start_cannot_silently_substitute_a_previous_turn() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let file = s.workdir.join("notes");
    let old = s.checkpoint("initial")?.unwrap();
    fs::write(&file, "keep")?;
    s.finish_checkpoint()?;
    // Reproduce a writer failing to get the Git index without allocating another 100 MiB.
    let lock = s.shadow_git.as_ref().unwrap().join("index.lock");
    fs::write(&lock, "locked")?;
    fs::write(s.workdir.join("new"), "turn two")?;
    assert!(s.checkpoint("cannot capture").is_err());
    fs::remove_file(lock)?;
    assert!(s.diff_commits(None, None)?.files.is_empty());
    assert!(s.undo(true).is_err());
    assert!(s.revert_specific_files(&["notes".into()]).is_err());
    s.checkpoint("third")?;
    fs::write(&file, "third")?;
    s.finish_checkpoint()?;
    assert!(s.rewind_code_to(&old.commit, true).is_err());
    s.undo(false)?;
    assert_eq!(fs::read_to_string(file)?, "keep");
    Ok(())
}

#[tokio::test]
async fn unrelated_import_does_not_consume_restore_budget_or_enter_the_index() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let note = s.workdir.join("notes");
    fs::write(&note, "before")?;
    let start = s.checkpoint("edit")?.unwrap();
    fs::write(&note, "agent")?;
    s.finish_checkpoint()?;
    for i in 0..11 {
        sized(&s.workdir.join(format!("local-{i}")), 10 * MIB)?;
    }
    fs::write(&note, "later")?;
    assert!(s.rewind_preview_commit(&start.commit)?[0].conflict);
    s.undo(true)?;
    assert_eq!(fs::read_to_string(&note)?, "before");
    s.put_back()?;
    assert_eq!(fs::read_to_string(&note)?, "later");
    let tracked = s.run_git(s.shadow_git.as_ref().unwrap(), &["ls-files", "--cached"])?;
    assert_eq!(tracked, b"notes\n");
    assert_eq!(fs::metadata(s.workdir.join("local-0"))?.len(), 10 * MIB);
    Ok(())
}

#[tokio::test]
async fn unstaged_blob_survives_project_prune_and_snapshot_gc() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let file = s.workdir.join("notes");
    git(&s.workdir, &["init", "-q"])?;
    fs::write(&file, "base")?;
    git(&s.workdir, &["add", "notes"])?;
    git(&s.workdir, &["commit", "-qm", "base"])?;
    fs::write(&file, "not committed")?;
    git(&s.workdir, &["add", "notes"])?;
    git(&s.workdir, &["reset", "-q", "HEAD", "--", "notes"])?;
    s.checkpoint("test")?;
    fs::write(&file, "agent")?;
    s.finish_checkpoint()?;
    maintenance::maintain(s.shadow_git.as_ref().unwrap(), false, now_f64())?;
    git(&s.workdir, &["prune", "--expire=now"])?;
    s.undo(false)?;
    assert_eq!(fs::read_to_string(&file)?, "not committed");
    Ok(())
}

fn lose_blob(s: &SnapshotManager, commit: &str) -> Result<()> {
    let repo = s.shadow_git.as_ref().unwrap();
    let oid = String::from_utf8(s.run_git(repo, &["rev-parse", &format!("{commit}:z")])?)?;
    fs::remove_file(repo.join("objects").join(&oid[..2]).join(oid[2..].trim()))?;
    Ok(())
}

#[tokio::test]
async fn unavailable_last_blob_blocks_all_files_even_in_forced_undo_and_put_back() -> Result<()> {
    let _guard = env_lock().lock().await;
    for put_back in [false, true] {
        let (_tmp, s) = fixture()?;
        let write = |v: &str| -> Result<()> {
            for name in ["a", "z"] {
                fs::write(s.workdir.join(name), format!("{name} {v}"))?;
            }
            Ok(())
        };
        write("start")?;
        let base = s.checkpoint("test")?.unwrap();
        write("agent")?;
        s.finish_checkpoint()?;
        if put_back {
            write("manual")?;
            s.undo(true)?;
            let backup: OverwrittenBackup =
                read_optional_json(&s.overwritten_backup_path())?.unwrap();
            lose_blob(&s, &backup.before_commit)?;
            assert!(s.put_back().is_err());
            assert!(s.overwritten_backup_path().exists());
        } else {
            lose_blob(&s, &base.commit)?;
            assert!(s.undo(true).is_err());
            assert_eq!(s.load_entries().len(), 1);
        }
        for name in ["a", "z"] {
            let expected = if put_back { "start" } else { "agent" };
            assert_eq!(
                fs::read_to_string(s.workdir.join(name))?,
                format!("{name} {expected}")
            );
        }
    }
    Ok(())
}

#[tokio::test]
async fn warming_index_never_freezes_the_baseline_before_the_turn() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let file = s.workdir.join("notes");
    git(&s.workdir, &["init", "-q"])?;
    fs::write(&file, "base")?;
    git(&s.workdir, &["add", "notes"])?;
    git(&s.workdir, &["commit", "-qm", "base"])?;
    s.warm_index()?;
    assert!(s.load_entries().is_empty());
    assert!(s.shadow_git.as_ref().unwrap().join("index").is_file());
    fs::write(&file, "later user edits")?;
    s.checkpoint("test")?;
    fs::write(&file, "agent")?;
    s.finish_checkpoint()?;
    s.undo(false)?;
    assert_eq!(fs::read_to_string(file)?, "later user edits");
    Ok(())
}

#[tokio::test]
async fn empty_and_unchanged_turns_remain_distinct_undo_points() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let first = s.checkpoint("empty")?.unwrap();
    let (a, b) = s.finish_checkpoint()?.unwrap();
    assert_eq!(a, first.commit);
    assert_eq!(a, b);
    assert!(pinned(&s, &a));
    let second = s.checkpoint("create")?.unwrap();
    assert_ne!(second.commit, a);
    let file = s.workdir.join(".hidden");
    fs::write(&file, "keep")?;
    let (from, to) = s.finish_checkpoint()?.unwrap();
    assert_ne!(from, to);
    assert_eq!(s.diff_commits(None, None)?.files[0].path, ".hidden");
    s.checkpoint("no edit")?;
    let (a, b) = s.finish_checkpoint()?.unwrap();
    assert_eq!(a, b);
    assert!(s.undo(false)?.files.is_empty());
    assert_eq!(fs::read_to_string(&file)?, "keep");
    s.undo(false)?;
    assert!(!file.exists());
    assert_eq!(s.load_entries().len(), 1);
    Ok(())
}

#[tokio::test]
async fn empty_fast_path_does_not_trust_a_shared_shadow_index() -> Result<()> {
    let _guard = env_lock().lock().await;
    let (_tmp, s) = fixture()?;
    let other = session(&s.workdir, "second")?;
    let file = s.workdir.join("file");
    fs::write(&file, "original")?;
    s.checkpoint("delete all")?;
    fs::remove_file(&file)?;
    // Another session has already captured the post-edit state. A clean private
    // index is not evidence that the first session didn't change anything.
    let empty = other.checkpoint("empty")?.unwrap();
    let repo = s.shadow_git.as_ref().unwrap();
    assert!(s.run_git(repo, &["ls-tree", &empty.commit])?.is_empty());
    other.finish_checkpoint()?;
    let (a, b) = s.finish_checkpoint()?.unwrap();
    assert_ne!(a, b);
    assert_eq!(s.diff_commits(None, None)?.files[0].status, "D");
    fs::write(&file, "previous")?;
    s.checkpoint("modify")?;
    fs::write(&file, "later")?;
    other.checkpoint("already changed")?;
    other.finish_checkpoint()?;
    let (a, b) = s.finish_checkpoint()?.unwrap();
    assert_ne!(a, b);
    assert_eq!(s.diff_commits(None, None)?.files[0].status, "M");
    Ok(())
}
