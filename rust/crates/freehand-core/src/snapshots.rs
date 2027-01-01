use crate::config::{ensure_dir_0700, freehand_home, write_atomic_0600};
use crate::session::{read_optional_json, MessageTurnIndex};
use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::Command;

mod capture;
pub(crate) mod worktree;
use crate::session::checkpoint::Checkpoint;
pub(crate) mod maintenance;
#[cfg(test)]
mod tests;
pub use capture::disk_free_bytes;
pub(crate) use capture::project_git;

const MIB: u64 = 1024 * 1024;
const MAX_TURN_BYTES: u64 = 100 * MIB;
const MIN_FREE_BYTES: u64 = 512 * MIB;
#[derive(Debug, thiserror::Error)]
pub(crate) enum SnapshotLimit {
    #[error("Not enough disk space for file history (512 MiB reserve).")]
    Disk,
    #[error("Changes exceed the 100 MiB file snapshot budget for this turn.")]
    Budget,
}

const ALWAYS_LEFT_OUT: &[&str] = &[
    "node_modules/",
    ".venv/",
    "venv/",
    "__pycache__/",
    "*.pyc",
    ".mypy_cache/",
    ".pytest_cache/",
    ".ruff_cache/",
    ".tox/",
    ".DS_Store",
    "target/",
];

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SnapshotEntry {
    pub commit: String,
    pub label: String,
    pub time: f64,
    pub owner: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub end_time: Option<f64>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ignored: Vec<String>,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gap_after: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChangedFileInfo {
    pub path: String,
    pub status: String,
    pub binary: bool,
    pub added: usize,
    pub deleted: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DiffReport {
    pub commit: Option<String>,
    pub to: Option<String>,
    pub files: Vec<ChangedFileInfo>,
    pub patch: String,
    pub cut: bool,
    pub label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoFileAction {
    pub status: String,
    pub path: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UndoOutcome {
    pub label: String,
    pub files: Vec<UndoFileAction>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindFilePreview {
    pub path: String,
    pub status: String,
    pub kept: bool,
    pub conflict: bool,
    pub binary: bool,
    pub added: usize,
    pub deleted: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RewindCodeOutcome {
    pub target_commit: String,
    pub files: Vec<UndoFileAction>,
    pub overwritten_conflicts: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct OverwrittenBackup {
    #[serde(default)]
    owner: Option<String>,
    before_commit: String,
    #[serde(default)]
    restored_commit: Option<String>,
    paths: Vec<String>,
}

#[derive(Debug, Clone)]
pub struct SnapshotManager {
    pub workdir: PathBuf,
    pub session_dir: PathBuf,
    pub session_id: String,
    pub shadow_git: Option<PathBuf>,
    pub disabled_reason: Option<String>,
}

impl SnapshotManager {
    pub fn new(workdir: &Path, session_dir: &Path, session_id: &str) -> Self {
        let canon = fs::canonicalize(workdir).unwrap_or_else(|_| workdir.to_path_buf());
        let home = dirs::home_dir();
        if canon == Path::new("/") || home.as_deref() == Some(canon.as_path()) {
            return Self {
                workdir: canon,
                session_dir: session_dir.to_path_buf(),
                session_id: session_id.to_string(),
                shadow_git: None,
                disabled_reason: Some(
                    "Undo snapshots are disabled in root or home directory.".into(),
                ),
            };
        }

        // Legacy per-session snapshots.git check
        let legacy = session_dir.join("snapshots.git");
        let shadow = if legacy.join("HEAD").exists() {
            legacy
        } else {
            store_for_workdir(&canon)
        };

        Self {
            workdir: canon,
            session_dir: session_dir.to_path_buf(),
            session_id: session_id.to_string(),
            shadow_git: Some(shadow),
            disabled_reason: None,
        }
    }

    /// Prepare only the private Git index. Never use a speculative scan as the user's undo point.
    pub fn warm_project(workdir: &Path) {
        let store = Self::new(workdir, &freehand_home().join("sessions"), "");
        let Some(shadow) = store.shadow_git.as_ref() else {
            return;
        };
        if shadow != &store_for_workdir(&store.workdir)
            || shadow.exists()
            || !workdir.join(".git").exists()
        {
            return;
        }
        let _ = std::thread::Builder::new()
            .name("snapshot-index".into())
            .spawn(move || {
                let _ = store.warm_index();
            });
    }

    fn warm_index(&self) -> Result<()> {
        let _guard = self.lock_store()?;
        let shadow = self.ensure_repo()?;
        if !shadow.join("index").try_exists()? && disk_free_bytes(&shadow)? > MIN_FREE_BYTES {
            self.prepare_index(&shadow)?;
        }
        Ok(())
    }

    pub fn snapshots_json_path(&self) -> PathBuf {
        self.session_dir.join("snapshots.json")
    }

    pub fn load_entries(&self) -> Vec<SnapshotEntry> {
        self.try_entries().unwrap_or_default()
    }

    fn try_entries(&self) -> Result<Vec<SnapshotEntry>> {
        let mut entries: Vec<SnapshotEntry> =
            read_optional_json(&self.snapshots_json_path())?.unwrap_or_default();
        // Old forks copied the entire parent index. Even a forced Undo must stay in this session.
        if let Some(parent) = entries.iter().rposition(|e| e.owner != self.session_id) {
            entries.drain(..=parent);
        }
        maintenance::retain(&mut entries, now_f64());
        Ok(entries)
    }

    fn lock_store(&self) -> Result<fs::File> {
        let path = self.shadow_git.as_ref().context("Snapshots disabled")?;
        ensure_dir_0700(path)?;
        let file = fs::File::options()
            .create(true)
            .append(true)
            .open(path.join("freehand.lock"))?;
        file.lock()?;
        Ok(file)
    }

    pub fn save_entries(&self, entries: &[SnapshotEntry]) -> Result<()> {
        let start = entries.len().saturating_sub(maintenance::MAX_CHECKPOINTS);
        let bytes = serde_json::to_vec_pretty(&entries[start..])?;
        write_atomic_0600(&self.snapshots_json_path(), &bytes)
    }

    fn ensure_repo(&self) -> Result<PathBuf> {
        let Some(shadow) = &self.shadow_git else {
            bail!(
                "{}",
                self.disabled_reason
                    .as_deref()
                    .unwrap_or("Snapshots disabled")
            );
        };
        if !shadow.join("HEAD").exists() {
            ensure_dir_0700(shadow)?;
            self.run_git(shadow, &["init", "-q"])?;
            fs::write(
                shadow.join("workdir"),
                self.workdir.to_string_lossy().as_bytes(),
            )?;

            let info_dir = shadow.join("info");
            fs::create_dir_all(&info_dir)?;
            let mut exclude = ALWAYS_LEFT_OUT.join("\n");
            exclude.push('\n');
            fs::write(info_dir.join("exclude"), exclude)?;

            // Borrow project git object store zero-copy if inside a git repo
            if let Some(common_dir) = crate::config::find_git_root(&self.workdir)
                .and_then(|_| project_git_common_dir(&self.workdir).ok())
            {
                let obj_dir = common_dir.join("objects");
                if obj_dir.is_dir() {
                    let alt_dir = shadow.join("objects").join("info");
                    fs::create_dir_all(&alt_dir)?;
                    fs::write(
                        alt_dir.join("alternates"),
                        format!("{}\n", obj_dir.display()),
                    )?;
                }
            }
        }
        Ok(shadow.clone())
    }

    fn git_cmd(&self, shadow: &Path) -> Command {
        let mut cmd = project_git(&self.workdir);
        cmd.args([
            "-c",
            "gc.auto=0",
            "-c",
            "core.quotePath=false",
            "-c",
            "core.autocrlf=false",
            "-c",
            "user.name=freehand",
            "-c",
            "user.email=freehand@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .arg(format!("--git-dir={}", shadow.display()))
        .arg(format!("--work-tree={}", self.workdir.display()))
        .current_dir(&self.workdir);
        cmd
    }

    fn run_git(&self, shadow: &Path, args: &[&str]) -> Result<Vec<u8>> {
        let out = self
            .git_cmd(shadow)
            .args(args)
            .output()
            .with_context(|| format!("failed running git {:?}", args))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr);
            bail!("git {:?} failed: {}", args, stderr.trim());
        }
        Ok(out.stdout)
    }

    fn commit_snapshot(&self, shadow: &Path, msg: &str) -> Result<String> {
        // A shared HEAD with parent links would retain every other session's expired files forever.
        let tree = String::from_utf8(self.run_git(shadow, &["write-tree"])?)?;
        let unique = format!("{} {msg}", uuid::Uuid::new_v4().simple());
        let raw = self.run_git(shadow, &["commit-tree", tree.trim(), "-m", &unique])?;
        let id = String::from_utf8(raw)?.trim().to_owned();
        self.run_git(shadow, &["update-ref", &format!("refs/freehand/{id}"), &id])?;
        Ok(id)
    }

    pub fn checkpoint(&self, label: &str) -> Result<Option<SnapshotEntry>> {
        if self.shadow_git.is_none() {
            return Ok(None);
        }
        let _guard = self.lock_store()?;
        let mut entries = self.try_entries()?;
        let shadow = self.ensure_repo()?;
        let short_label: String = label.chars().take(200).collect();
        let before = match self.capture(&shadow, "before turn", MAX_TURN_BYTES, None) {
            Ok(capture) => capture,
            Err(err) => {
                // A failed start must not make /undo silently select the previous successful turn.
                if let Some(last) = entries.last_mut() {
                    last.gap_after = true;
                    self.save_entries(&entries)?;
                }
                return Err(err);
            }
        };
        let now = now_f64();
        let entry = SnapshotEntry {
            ignored: before.ignored,
            commit: before.commit,
            bytes: before.bytes,
            gap_after: false,
            label: short_label,
            time: now,
            owner: self.session_id.clone(),
            end: None,
            end_time: None,
        };
        entries.push(entry.clone());
        self.save_entries(&entries)?;
        drop(_guard);
        maintenance::schedule(&shadow);
        Ok(Some(entry))
    }

    pub fn finish_checkpoint(&self) -> Result<Option<(String, String)>> {
        if self.shadow_git.is_none() {
            return Ok(None);
        }
        let _guard = self.lock_store()?;
        let shadow = self.ensure_repo()?;
        let mut entries = self.try_entries()?;
        let Some(last) = entries.last_mut() else {
            return Ok(None);
        };
        if last.end.is_some() || last.end_time.is_some() {
            bail!("The checkpoint is already closed.");
        }
        let after = match self.capture(
            &shadow,
            "after turn",
            MAX_TURN_BYTES.saturating_sub(last.bytes),
            Some(&last.commit),
        ) {
            Ok(after) => after,
            Err(err) => {
                // Keep a gap: force must never span an unmeasured turn, but this turn is no longer active.
                last.end_time = Some(now_f64());
                self.save_entries(&entries)?;
                return Err(err);
            }
        };
        let end_sha = after.commit;
        last.bytes += after.bytes;
        last.ignored.extend(after.ignored);
        last.ignored.sort_unstable();
        last.ignored.dedup();
        let start_sha = last.commit.clone();
        last.end = Some(end_sha.clone());
        last.end_time = Some(now_f64());
        self.save_entries(&entries)?;
        Ok(Some((start_sha, end_sha)))
    }

    pub fn diff_commits(
        &self,
        from_commit: Option<&str>,
        to_commit: Option<&str>,
    ) -> Result<DiffReport> {
        self.diff_report(from_commit, to_commit, true)
    }

    pub(crate) fn changed_files(&self, from: &str, to: &str) -> Result<Vec<ChangedFileInfo>> {
        if from == to {
            return Ok(Vec::new());
        }
        Ok(self.diff_report(Some(from), Some(to), false)?.files)
    }

    fn diff_report(
        &self,
        from_commit: Option<&str>,
        to_commit: Option<&str>,
        patch: bool,
    ) -> Result<DiffReport> {
        let Some(shadow) = &self.shadow_git else {
            return Ok(DiffReport::default());
        };
        if !shadow.join("HEAD").exists() {
            return Ok(DiffReport::default());
        }
        let entries = self.try_entries()?;
        let Some(last) = entries.last() else {
            return Ok(DiffReport::default());
        };
        if from_commit.is_none() && last.gap_after {
            return Ok(DiffReport::default());
        }
        let from = from_commit.unwrap_or(&last.commit);
        let Some(to) = to_commit.or(last.end.as_deref()) else {
            return Ok(DiffReport::default());
        };
        let Some(first) = entries.iter().position(|e| e.commit == from) else {
            return Ok(DiffReport::default());
        };
        let Some(end) = entries[first..]
            .iter()
            .position(|e| e.end.as_deref() == Some(to))
        else {
            return Ok(DiffReport::default());
        };
        let span = &entries[first..=first + end];
        if span.iter().any(|e| e.end.is_none()) {
            return Ok(DiffReport::default());
        }
        let mut changes = self.changed_paths(shadow, from, Some(to))?;
        let mut excluded = Vec::new();
        changes.retain(|(_, rel)| {
            if span.iter().any(|e| omitted(&e.ignored, rel)) {
                excluded.push(format!(":(exclude,literal){rel}"));
                return false;
            }
            true
        });
        let mut report = DiffReport {
            commit: Some(from.to_owned()),
            to: Some(to.to_owned()),
            label: span[0].label.clone(),
            ..Default::default()
        };
        if changes.is_empty() {
            return Ok(report);
        }
        let mut args = vec!["diff", "-z", "--numstat", "--no-renames", from];
        args.push(to);
        args.push("--");
        let raw = self.run_git(shadow, &args)?;
        let mut stats = BTreeMap::new();
        for line in std::str::from_utf8(&raw)?.split_terminator('\0') {
            let mut fields = line.splitn(3, '\t');
            let a = fields.next().context("missing additions")?;
            let d = fields.next().context("missing deletions")?;
            let path = fields.next().context("missing file name")?;
            stats.insert(
                path,
                (
                    a == "-" || d == "-",
                    a.parse().unwrap_or(0),
                    d.parse().unwrap_or(0),
                ),
            );
        }
        report.files = changes
            .into_iter()
            .map(|(status, path)| {
                let (binary, added, deleted) =
                    stats.get(path.as_str()).copied().unwrap_or_default();
                ChangedFileInfo {
                    path,
                    status,
                    binary,
                    added,
                    deleted,
                }
            })
            .collect();

        // Turn-end events only need the list. Generate the patch on demand in the review API.
        if !patch {
            return Ok(report);
        }
        // A text patch can be much larger than the files. Bound memory before decoding UTF-8.
        const LIMIT: usize = 200_000;
        let mut git = self
            .git_cmd(shadow)
            .args(["diff", "--no-renames", from, to, "--"])
            .args(excluded)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        let mut buf = Vec::new();
        let read = git
            .stdout
            .take()
            .unwrap()
            .take(LIMIT as u64 + 1)
            .read_to_end(&mut buf);
        let status = git.wait()?;
        read?;
        anyhow::ensure!(status.success() || buf.len() > LIMIT, "git diff failed");
        let mut patch = String::from_utf8_lossy(&buf).into_owned();
        let cut = patch.len() > LIMIT;
        if cut {
            patch.truncate(patch.floor_char_boundary(LIMIT));
        }

        report.patch = patch;
        report.cut = cut;
        Ok(report)
    }

    fn changed_paths(
        &self,
        shadow: &Path,
        from: &str,
        to: Option<&str>,
    ) -> Result<Vec<(String, String)>> {
        if to == Some(from) {
            return Ok(Vec::new());
        }
        let mut args = vec!["diff", "-z", "--name-status", "--no-renames", from];
        args.extend(to);
        args.push("--");
        let raw = self.run_git(shadow, &args)?;
        let mut fields = std::str::from_utf8(&raw)?.split_terminator('\0');
        let mut result = Vec::new();
        while let Some(status) = fields.next() {
            let path = fields.next().context("missing path in git diff")?;
            result.push((status.to_owned(), path.to_owned()));
        }
        Ok(result)
    }

    pub fn undo(&self, force: bool) -> Result<UndoOutcome> {
        let _session = crate::session::lock_session(&self.session_dir)?;
        self.undo_locked(force, None, None)
    }

    pub fn undo_preview(&self) -> Result<FilePreview> {
        let _session = crate::session::lock_session(&self.session_dir)?;
        self.preview_locked(None)
    }

    pub(crate) fn undo_locked(
        &self,
        force: bool,
        selected: Option<&[String]>,
        expected: Option<&str>,
    ) -> Result<UndoOutcome> {
        // The review drawer previews the full turn. Check that plan before narrowing it
        // to the chosen paths; a different latest turn may also have edited the same path.
        let filter = if expected.is_some() { None } else { selected };
        let mut plan = self.plan_locked(None, filter, expected)?;
        if let (Some(paths), Some(_)) = (selected, expected) {
            anyhow::ensure!(
                !paths.is_empty()
                    && paths
                        .iter()
                        .all(|rel| plan.steps.iter().any(|s| &s.path == rel)),
                "Review the changes again before restoring these files."
            );
            plan.steps.retain(|step| paths.contains(&step.path));
        }
        let label = plan.entries[plan.at].label.clone();
        let result = self.apply_files(plan, force, selected.is_some())?;
        Ok(UndoOutcome {
            label,
            files: result.files,
        })
    }

    fn tree_entry(&self, shadow: &Path, commit: &str, rel: &str) -> Result<Option<String>> {
        let path = format!(":(literal){rel}");
        let raw = self.run_git(shadow, &["ls-tree", "-z", commit, "--", &path])?;
        if raw.is_empty() {
            return Ok(None);
        }
        let (entry, _) = std::str::from_utf8(&raw)?
            .split_once('\t')
            .context("missing tree entry")?;
        if entry.starts_with("160000 ") {
            return Err(nested_repository(rel));
        }
        if !entry.contains(" blob ") {
            bail!("Refusing to replace a directory or nested Git repository: {rel}");
        }
        Ok(Some(entry.to_string()))
    }

    fn read_blob(&self, shadow: &Path, commit: &str, rel_path: &str) -> Option<Vec<u8>> {
        let spec = format!("{commit}:{rel_path}");
        let out = self
            .git_cmd(shadow)
            .args(["cat-file", "blob", &spec])
            .output()
            .ok()?;
        if out.status.success() {
            Some(out.stdout)
        } else {
            None
        }
    }

    fn merge_three_blobs(
        &self,
        shadow: &Path,
        current: &[u8],
        turn_end: &[u8],
        turn_start: &[u8],
    ) -> Result<Option<Vec<u8>>> {
        let dir = tempfile::tempdir()?;
        let p_cur = dir.path().join("current");
        let p_end = dir.path().join("end");
        let p_start = dir.path().join("start");
        fs::write(&p_cur, current)?;
        fs::write(&p_end, turn_end)?;
        fs::write(&p_start, turn_start)?;

        let out = self
            .git_cmd(shadow)
            .args(["merge-file", "-p"])
            .arg(&p_cur)
            .arg(&p_end)
            .arg(&p_start)
            .output()?;
        if out.status.success() {
            Ok(Some(out.stdout))
        } else {
            Ok(None)
        }
    }

    fn overwritten_backup_path(&self) -> PathBuf {
        self.session_dir
            .join(".state")
            .join("overwritten_backup.json")
    }

    fn resolve_commit_for_turn(&self, target_turn_idx: usize) -> Result<String> {
        let messages: Vec<MessageTurnIndex> =
            read_optional_json(&self.session_dir.join("messages.json"))?.unwrap_or_default();
        messages
            .get(target_turn_idx)
            .and_then(|m| m.commit.clone())
            .filter(|c| !c.trim().is_empty())
            .with_context(|| {
                format!("No saved file checkpoint found for turn index {target_turn_idx}.")
            })
    }

    /// Previews what rewinding files back to `target_turn_idx` would do to each file
    /// (preserving post-turn user edits via 3-way merge and flagging overlapping conflicts), without modifying disk.
    pub fn rewind_preview(&self, target_turn_idx: usize) -> Result<Vec<RewindFilePreview>> {
        let commit = self.resolve_commit_for_turn(target_turn_idx)?;
        self.rewind_preview_commit(&commit)
    }

    /// Previews what rewinding files back to `target_commit` would do to each file.
    pub fn rewind_preview_commit(&self, target_commit: &str) -> Result<Vec<RewindFilePreview>> {
        Ok(self.preview_locked(Some(target_commit))?.files)
    }

    pub(crate) fn plan_locked(
        &self,
        target: Option<&str>,
        selected: Option<&[String]>,
        expected: Option<&str>,
    ) -> Result<RestorePlan> {
        let guard = self.lock_store()?;
        let shadow = self.ensure_repo()?;
        let entries = self.try_entries()?;
        let at = match target {
            Some(id) => entries.iter().position(|e| e.commit == id)
                .context("That file checkpoint is no longer in this session; only the conversation can go back.")?,
            None => entries.len().checked_sub(1).context("Nothing to undo in this session.")?,
        };
        let (now_commit, steps) = self.plan_multi_turn_rewind(&shadow, &entries[at..], selected)?;
        // A capture gets a random commit ID every time. Bind the actual source blob IDs,
        // including conflict contents, not just filenames or line counts from the preview.
        let mut digest = Sha256::new();
        serde_json::to_writer(
            &mut digest,
            &(&self.session_id, &self.workdir, &entries[at..]),
        )?;
        for step in &steps {
            serde_json::to_writer(&mut digest, &(&step.path, &step.original, step.how))?;
            if let PlannedTarget::Merged(data) = &step.target {
                digest.update(Sha256::digest(data));
            }
        }
        let revision = hex::encode(digest.finalize());
        anyhow::ensure!(
            expected.is_none_or(|v| v == revision),
            "Files or checkpoint changed. Review the changes again."
        );
        Ok(RestorePlan {
            guard,
            shadow,
            entries,
            at,
            now_commit,
            steps,
            revision,
        })
    }

    pub(crate) fn preview_locked(&self, target: Option<&str>) -> Result<FilePreview> {
        let RestorePlan {
            guard: _guard,
            shadow,
            entries,
            at,
            now_commit,
            steps,
            revision,
        } = self.plan_locked(target, None, None)?;
        let mut previews = Vec::with_capacity(steps.len());

        for step in steps {
            let now_blob = self.read_blob(&shadow, &now_commit, &step.path);
            let target_blob = match &step.target {
                PlannedTarget::Absent => None,
                PlannedTarget::Commit { commit, .. } => self.read_blob(&shadow, commit, &step.path),
                PlannedTarget::Merged(bytes) => Some(bytes.clone()),
            };

            let status = match (&now_blob, &target_blob) {
                (None, Some(_)) => "D", // deleted since checkpoint -> will come back
                (Some(_), None) => "A", // added since checkpoint -> will be removed
                _ => "M",
            }
            .to_string();

            let binary = now_blob.as_ref().map(|b| b.contains(&0)).unwrap_or(false)
                || target_blob
                    .as_ref()
                    .map(|b| b.contains(&0))
                    .unwrap_or(false);
            let (added, deleted) = if binary {
                (0, 0)
            } else {
                count_line_deltas(
                    now_blob.as_deref().unwrap_or(b""),
                    target_blob.as_deref().unwrap_or(b""),
                )
            };

            previews.push(RewindFilePreview {
                path: step.path,
                status,
                kept: step.how == StepHow::Kept,
                conflict: step.how == StepHow::Conflict,
                binary,
                added,
                deleted,
            });
        }

        let entry = &entries[at];
        Ok(FilePreview {
            files: previews,
            revision,
            commit: entry.commit.clone(),
            to: entry.end.clone(),
            label: entry.label.clone(),
        })
    }

    /// Rewinds working-tree files back to `target_commit` across one or more turns, preserving unrelated
    /// user edits via 3-way merge. Refuses on overlapping conflicts unless `force = true` (when `force = true`,
    /// records a backup of overwritten user edits restorable via `put_back()`).
    pub fn rewind_code_to(&self, target_commit: &str, force: bool) -> Result<RewindCodeOutcome> {
        let _session = crate::session::lock_session(&self.session_dir)?;
        let plan = self.plan_locked(Some(target_commit), None, None)?;
        self.apply_files(plan, force, false)
    }

    pub(crate) fn apply_files(
        &self,
        plan: RestorePlan,
        force: bool,
        selective: bool,
    ) -> Result<RewindCodeOutcome> {
        let mut cp = Checkpoint::begin(&self.session_dir)?;
        match self.restore_steps(plan, force, selective, &mut cp) {
            Ok(outcome) => {
                cp.commit_files()?;
                Ok(outcome)
            }
            Err(err) => Err(cp.abort(err)),
        }
    }

    pub(crate) fn restore_steps(
        &self,
        plan: RestorePlan,
        force: bool,
        selective: bool,
        cp: &mut Checkpoint,
    ) -> Result<RewindCodeOutcome> {
        let RestorePlan {
            guard,
            shadow,
            entries,
            at,
            now_commit,
            steps,
            ..
        } = plan;
        cp.store = Some(guard);
        let target_commit = &entries[at].commit;
        let conflicts: Vec<String> = steps
            .iter()
            .filter(|s| s.how == StepHow::Conflict)
            .map(|s| s.path.clone())
            .collect();

        if !conflicts.is_empty() && !force {
            bail!(
                "{} changed after the agent edited {}, in the same places. Nothing was restored.",
                conflicts.join(", "),
                if conflicts.len() > 1 { "them" } else { "it" }
            );
        }

        for step in &steps {
            if let PlannedTarget::Commit { oid, .. } = &step.target {
                self.prepare_restore_blob(&shadow, oid, &step.path)?;
            }
        }
        let backup_path = self.overwritten_backup_path();
        let mut backup = OverwrittenBackup {
            owner: Some(self.session_id.clone()),
            before_commit: now_commit.clone(),
            restored_commit: None,
            paths: conflicts.clone(),
        };
        if !conflicts.is_empty() {
            write_atomic_0600(&backup_path, &serde_json::to_vec_pretty(&backup)?)?;
        }
        let actions = worktree::apply(self, &shadow, &cp.pending_dir(), &now_commit, &steps)?;

        if !conflicts.is_empty() {
            backup.restored_commit = Some(
                self.capture_restore(&shadow, "after forced restore", &conflicts)?
                    .commit,
            );
            write_atomic_0600(&backup_path, &serde_json::to_vec_pretty(&backup)?)?;
        }
        if !selective {
            self.save_entries(&entries[..at])?;
        }
        Ok(RewindCodeOutcome {
            target_commit: target_commit.to_string(),
            files: actions,
            overwritten_conflicts: conflicts,
        })
    }

    /// Reverts only the specified relative file `paths` back to the latest turn checkpoint,
    /// keeping the session's checkpoints intact.
    pub fn revert_specific_files(&self, paths: &[String]) -> Result<UndoOutcome> {
        if paths.is_empty() {
            bail!("No file paths specified to revert.");
        }
        for rel in paths {
            validate_safe_rel_path(&self.workdir, rel)?;
        }
        let _session = crate::session::lock_session(&self.session_dir)?;
        self.undo_locked(false, Some(paths), None)
    }

    /// Restores user edits that were overwritten by a forced `rewind_code_to(..., true)`.
    pub fn put_back(&self) -> Result<UndoOutcome> {
        let _session = crate::session::lock_session(&self.session_dir)?;
        let _guard = self.lock_store()?;
        let shadow = self.ensure_repo()?;
        let backup_path = self.overwritten_backup_path();
        if !backup_path.is_file() {
            bail!("There are no overwritten changes to put back.");
        }
        let raw = fs::read_to_string(&backup_path)?;
        let backup: OverwrittenBackup =
            serde_json::from_str(&raw).context("corrupt overwritten backup metadata")?;

        if backup
            .owner
            .as_ref()
            .is_some_and(|id| id != &self.session_id)
        {
            bail!("The backup belongs to a different conversation.");
        }
        let after = backup
            .restored_commit
            .as_deref()
            .context("Incomplete restore. Review your files before restoring.")?;
        let current = self.capture_restore(&shadow, "before put back", &backup.paths)?;
        let now = current.commit;
        let mut plan = Vec::new();
        for rel in &backup.paths {
            validate_safe_rel_path(&self.workdir, rel)?;
            if omitted(&current.ignored, rel) {
                bail!("Cannot put back an excluded file: {rel}. Nothing was restored.");
            }
            if self.tree_entry(&shadow, after, rel)? != self.tree_entry(&shadow, &now, rel)? {
                bail!("File changed after the rewind: {rel}. Nothing was restored.");
            }
            let entry = self.tree_entry(&shadow, &backup.before_commit, rel)?;
            if let Some(oid) = &entry {
                self.prepare_restore_blob(&shadow, oid, rel)?;
            }
            plan.push((rel, entry.is_some()));
        }
        let mut actions = Vec::new();
        for (rel, restore) in plan {
            if restore {
                let existed = self.workdir.join(rel).exists();
                let lit = format!(":(literal){rel}");
                self.run_git(&shadow, &["checkout", &backup.before_commit, "--", &lit])?;
                actions.push(UndoFileAction {
                    status: if existed { "M".into() } else { "A".into() },
                    path: rel.clone(),
                });
            } else {
                self.remove_file_and_empty_parents(rel)?;
                actions.push(UndoFileAction {
                    status: "D".into(),
                    path: rel.clone(),
                });
            }
        }

        let _ = fs::remove_file(&backup_path);
        Ok(UndoOutcome {
            label: "put back overwritten changes".into(),
            files: actions,
        })
    }

    fn remove_file_and_empty_parents(&self, rel: &str) -> Result<()> {
        let target = self.workdir.join(rel);
        if target.exists() || fs::symlink_metadata(&target).is_ok() {
            fs::remove_file(&target)?;
        }
        let mut parent = target.parent();
        while let Some(dir) = parent {
            if dir == self.workdir {
                break;
            }
            let is_empty = fs::read_dir(dir)
                .ok()
                .map(|mut it| it.next().is_none())
                .unwrap_or(false);
            if is_empty {
                let _ = fs::remove_dir(dir);
                parent = dir.parent();
            } else {
                break;
            }
        }
        Ok(())
    }

    fn check_for_overlap(&self, slice: &[SnapshotEntry]) -> Result<()> {
        let Some(root) = self
            .session_dir
            .parent()
            .filter(|p| p.ends_with("sessions"))
        else {
            return Ok(());
        };
        for peer in fs::read_dir(root)? {
            let peer = peer?;
            if !peer.file_type()?.is_dir() || peer.path() == self.session_dir {
                continue;
            }
            let Ok(Some(cfg)) =
                read_optional_json::<serde_json::Value>(&peer.path().join("config.json"))
            else {
                continue;
            };
            let Some(workdir) = cfg.get("workdir").and_then(serde_json::Value::as_str) else {
                continue;
            };
            if fs::canonicalize(workdir).ok().as_ref() != Some(&self.workdir) {
                continue;
            }
            let mut others: Vec<SnapshotEntry> =
                read_optional_json(&peer.path().join("snapshots.json"))?.unwrap_or_default();
            maintenance::retain(&mut others, now_f64());
            for other in others {
                if other.owner != peer.file_name().to_string_lossy() {
                    continue;
                }
                if slice.iter().any(|turn| {
                    turn.commit != other.commit
                        && other.time < turn.end_time.unwrap_or(f64::INFINITY)
                        && turn.time < other.end_time.unwrap_or(f64::INFINITY)
                }) {
                    bail!("Another session worked in this folder during the turn. Review the changes in Git.");
                }
            }
        }
        Ok(())
    }

    fn plan_multi_turn_rewind(
        &self,
        shadow: &Path,
        slice: &[SnapshotEntry],
        selected: Option<&[String]>,
    ) -> Result<(String, Vec<PlannedStep>)> {
        if slice.is_empty() {
            return Ok((String::new(), Vec::new()));
        }
        if slice.iter().any(|entry| entry.gap_after) {
            bail!("A later turn has no file snapshot. Nothing was restored.");
        }
        if slice
            .iter()
            .any(|entry| entry.end.as_deref().is_none_or(str::is_empty))
        {
            bail!("Missing turn end. Review the diff and restore individual changes in Git.");
        }
        self.check_for_overlap(slice)?;

        let mut owned_paths = std::collections::BTreeSet::new();
        for entry in slice {
            for (_, rel) in self.changed_paths(shadow, &entry.commit, entry.end.as_deref())? {
                if selected.is_none_or(|paths| paths.contains(&rel)) {
                    validate_safe_rel_path(&self.workdir, &rel)?;
                    owned_paths.insert(rel);
                }
            }
        }

        let owned_paths: Vec<_> = owned_paths.into_iter().collect();
        let current = self.capture_restore(shadow, "before safe restore", &owned_paths)?;
        let now_commit = current.commit;
        let first_commit = &slice[0].commit;
        let mut steps = Vec::new();

        for path in owned_paths {
            // Even a forced multi-turn conflict falls back to the earliest snapshot. An
            // ignored path there has no recoverable baseline: absence does not mean deletion.
            if omitted(&current.ignored, &path)
                || slice.iter().any(|entry| omitted(&entry.ignored, &path))
            {
                continue;
            }
            let now_oid = self.tree_entry(shadow, &now_commit, &path)?;
            let mut cur_target = match &now_oid {
                Some(oid) => PlannedTarget::Commit {
                    commit: now_commit.clone(),
                    oid: oid.clone(),
                },
                None => PlannedTarget::Absent,
            };
            let mut how = StepHow::Restore;

            for entry in slice.iter().rev() {
                let end_c = entry.end.as_deref().context("missing turn end")?;
                let before_oid = self.tree_entry(shadow, &entry.commit, &path)?;
                let after_oid = self.tree_entry(shadow, end_c, &path)?;
                if before_oid == after_oid {
                    continue;
                }
                let matches_after = match (&cur_target, &after_oid) {
                    (PlannedTarget::Absent, None) => true,
                    (PlannedTarget::Commit { oid, .. }, Some(a_oid)) => oid == a_oid,
                    (PlannedTarget::Merged(bytes), Some(_)) => self
                        .read_blob(shadow, end_c, &path)
                        .map(|ab| ab == *bytes)
                        .unwrap_or(false),
                    _ => false,
                };

                if matches_after {
                    cur_target = match before_oid {
                        Some(oid) => PlannedTarget::Commit {
                            commit: entry.commit.clone(),
                            oid,
                        },
                        None => PlannedTarget::Absent,
                    };
                    continue;
                }

                let plain =
                    |entry: &Option<String>| entry.as_deref().is_some_and(|e| e.starts_with("100"));
                let can_merge = plain(&before_oid)
                    && before_oid
                        .as_deref()
                        .and_then(|e| e.split_once(' '))
                        .map(|pair| pair.0)
                        == after_oid
                            .as_deref()
                            .and_then(|e| e.split_once(' '))
                            .map(|pair| pair.0)
                    && plain(&now_oid);
                let cur_bytes = match &cur_target {
                    PlannedTarget::Absent => None,
                    PlannedTarget::Commit { commit, .. } => self.read_blob(shadow, commit, &path),
                    PlannedTarget::Merged(b) => Some(b.clone()),
                };
                let after_bytes = self.read_blob(shadow, end_c, &path);
                let before_bytes = self.read_blob(shadow, &entry.commit, &path);

                let merged_opt = match (cur_bytes, after_bytes, before_bytes) {
                    (Some(c), Some(a), Some(b))
                        if can_merge && !c.contains(&0) && !a.contains(&0) && !b.contains(&0) =>
                    {
                        self.merge_three_blobs(shadow, &c, &a, &b)?
                    }
                    _ => None,
                };

                if let Some(merged) = merged_opt {
                    cur_target = PlannedTarget::Merged(merged);
                    how = StepHow::Kept;
                } else {
                    how = StepHow::Conflict;
                    cur_target = match self.tree_entry(shadow, first_commit, &path)? {
                        Some(oid) => PlannedTarget::Commit {
                            commit: first_commit.clone(),
                            oid,
                        },
                        None => PlannedTarget::Absent,
                    };
                    break;
                }
            }

            let unchanged = match (&cur_target, &now_oid) {
                (PlannedTarget::Absent, None) => true,
                (PlannedTarget::Commit { oid, .. }, Some(n_oid)) => oid == n_oid,
                (PlannedTarget::Merged(bytes), Some(_)) => self
                    .read_blob(shadow, &now_commit, &path)
                    .map(|nb| nb == *bytes)
                    .unwrap_or(false),
                _ => false,
            };

            if !unchanged {
                steps.push(PlannedStep {
                    path,
                    how,
                    original: now_oid,
                    target: cur_target,
                });
            }
        }

        Ok((now_commit, steps))
    }
}

pub(crate) struct RestorePlan {
    guard: fs::File,
    shadow: PathBuf,
    entries: Vec<SnapshotEntry>,
    at: usize,
    now_commit: String,
    steps: Vec<PlannedStep>,
    revision: String,
}

#[derive(Debug, Serialize)]
pub struct FilePreview {
    pub files: Vec<RewindFilePreview>,
    pub revision: String,
    pub commit: String,
    pub to: Option<String>,
    pub label: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
enum StepHow {
    Restore,
    Kept,
    Conflict,
}

#[derive(Debug, Clone)]
enum PlannedTarget {
    Absent,
    Commit { commit: String, oid: String },
    Merged(Vec<u8>),
}

#[derive(Debug, Clone)]
struct PlannedStep {
    original: Option<String>,
    path: String,
    how: StepHow,
    target: PlannedTarget,
}

fn count_line_deltas(old_bytes: &[u8], new_bytes: &[u8]) -> (usize, usize) {
    let old_text = String::from_utf8_lossy(old_bytes);
    let new_text = String::from_utf8_lossy(new_bytes);
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();

    // Trim shared prefix and suffix, then count LCS on middle region
    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }
    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let a = &old_lines[prefix..old_end];
    let b = &new_lines[prefix..new_end];
    if a.is_empty() {
        return (0, b.len());
    }
    if b.is_empty() {
        return (a.len(), 0);
    }
    if a.len().saturating_mul(b.len()) > 4_000_000 {
        return (a.len(), b.len());
    }
    let mut prev = vec![0usize; b.len() + 1];
    let mut curr = vec![0usize; b.len() + 1];
    for &line_a in a {
        for (j, &line_b) in b.iter().enumerate() {
            curr[j + 1] = if line_a == line_b {
                prev[j] + 1
            } else {
                prev[j + 1].max(curr[j])
            };
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let lcs = prev[b.len()];
    // Note: relative to checkpoint -> current working tree:
    // lines present now (`a`) not in target (`b`) were added since checkpoint; lines in target (`b`) not now were deleted.
    let added_since_cp = a.len().saturating_sub(lcs);
    let deleted_since_cp = b.len().saturating_sub(lcs);
    (added_since_cp, deleted_since_cp)
}

pub fn store_for_workdir(canon_workdir: &Path) -> PathBuf {
    freehand_home()
        .join("snapshots")
        .join(store_name(canon_workdir))
}

fn store_name(canon_workdir: &Path) -> String {
    let base_name = canon_workdir
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "work".into());
    let safe_name: String = base_name
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .take(40)
        .collect();
    let mut hasher = Sha256::new();
    hasher.update(canon_workdir.to_string_lossy().as_bytes());
    let hex_hash = hex::encode(hasher.finalize());
    format!("{}-{}", safe_name, &hex_hash[..16])
}

fn project_git_common_dir(workdir: &Path) -> Result<PathBuf> {
    let out = project_git(workdir)
        .args(["rev-parse", "--git-common-dir"])
        .current_dir(workdir)
        .output()?;
    if !out.status.success() {
        return Err(anyhow!("not a git repository"));
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_string();
    let p = PathBuf::from(&raw);
    if p.is_absolute() {
        Ok(p)
    } else {
        Ok(workdir.join(p))
    }
}

fn omitted(names: &[String], rel: &str) -> bool {
    names
        .iter()
        .any(|name| name == rel || (name.ends_with('/') && rel.starts_with(name)))
}

fn nested_repository(rel: &str) -> anyhow::Error {
    anyhow!("Cannot restore files: nested Git repository at {rel}. The checkpoint does not contain its files or \
        history. No files were changed; checkpoints were kept. Restore other files individually or use Git \
        for this repository.")
}

fn validate_safe_rel_path(workdir: &Path, rel: &str) -> Result<()> {
    let p = Path::new(rel);
    if p.is_absolute() {
        bail!("refusing absolute path in snapshot: {rel}");
    }
    for comp in p.components() {
        match comp {
            std::path::Component::ParentDir => bail!("refusing '..' path in snapshot: {rel}"),
            std::path::Component::Normal(os) if os == ".git" => {
                bail!("refusing nested .git path in snapshot: {rel}")
            }
            _ => {}
        }
    }
    if rel.is_empty() || p == Path::new(".") {
        bail!("invalid file path in snapshot");
    }
    let full = workdir.join(p);
    let mut current = workdir.to_path_buf();
    for component in p.components() {
        current.push(component);
        match fs::symlink_metadata(&current) {
            Ok(meta) if current != full && !meta.is_dir() => {
                bail!("refusing restore through a non-directory: {rel}")
            }
            Ok(meta) if meta.is_dir() => {
                match fs::symlink_metadata(current.join(".git")) {
                    Ok(_) => {
                        return Err(nested_repository(
                            &current.strip_prefix(workdir)?.to_string_lossy(),
                        ))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(e.into()),
                }
                if current == full {
                    bail!("Refusing to replace a directory: {rel}");
                }
            }
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => return Err(err.into()),
            _ => {}
        }
    }
    Ok(())
}

fn now_f64() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64())
        .unwrap_or(0.0)
}
