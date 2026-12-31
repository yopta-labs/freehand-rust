use super::*;
use std::collections::BTreeSet;
use std::io::{Read, Seek, Write};

const MAX_FILE_BYTES: u64 = 10 * MIB;
const DOWNLOADS: [&str; 3] = [".part", ".crdownload", ".download"];

pub(super) struct Capture {
    pub commit: String,
    pub ignored: Vec<String>,
    pub bytes: u64,
}

struct Scan {
    ignored: BTreeSet<String>,
    remove: BTreeSet<String>,
    changed: BTreeSet<String>,
}

pub fn disk_free_bytes(path: &Path) -> std::io::Result<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes())?;
        let mut stat = std::mem::MaybeUninit::uninit();
        // SAFETY: the string outlives statvfs and the buffer is initialized on success.
        if unsafe { libc::statvfs(c_path.as_ptr(), stat.as_mut_ptr()) } != 0 {
            return Err(std::io::Error::last_os_error());
        }
        let stat = unsafe { stat.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        Ok((stat.f_bavail as u64).saturating_mul(stat.f_frsize as u64))
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        #[link(name = "kernel32")]
        extern "system" {
            fn GetDiskFreeSpaceExW(
                dir: *const u16,
                available: *mut u64,
                total: *mut u64,
                free: *mut u64,
            ) -> i32;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        let mut available = 0;
        // SAFETY: wide is NUL terminated, available is writable, other outputs are optional.
        let ok = unsafe {
            GetDiskFreeSpaceExW(
                wide.as_ptr(),
                &mut available,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(available)
    }
    #[cfg(not(any(unix, windows)))]
    Err(std::io::ErrorKind::Unsupported.into())
}

fn check_space(available: u64, additional: u64) -> Result<()> {
    if available < MIN_FREE_BYTES + additional {
        bail!(SnapshotLimit::Disk);
    }
    Ok(())
}

fn is_download(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    DOWNLOADS.iter().any(|suffix| lower.ends_with(suffix))
}

fn file_mode(meta: &fs::Metadata) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o100 != 0 {
            return "100755";
        }
    }
    #[cfg(not(unix))]
    let _ = meta;
    "100644"
}

// Snapshot the bounded bytes, not a path that Git will reopen after the size check.
fn copy_blob(source: &Path, meta: &fs::Metadata, dest: &Path) -> Result<Option<&'static str>> {
    if meta.is_symlink() {
        fs::write(dest, fs::read_link(source)?.as_os_str().as_encoded_bytes())?;
        return Ok(Some("120000"));
    }
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let mut file = options.open(source)?;
    if !file.metadata()?.is_file() {
        return Ok(None);
    }
    let mut out = fs::File::create(dest)?;
    let copied = std::io::copy(&mut (&mut file).take(meta.len() + 1), &mut out)?;
    if copied != meta.len() || file.metadata()?.modified()? != meta.modified()? {
        return Ok(None);
    }
    Ok(Some(file_mode(meta)))
}

pub(crate) fn project_git(dir: &Path) -> Command {
    let mut cmd = Command::new("git");
    for (name, _) in std::env::vars_os() {
        if name.to_string_lossy().starts_with("GIT_") {
            cmd.env_remove(name);
        }
    }
    cmd.current_dir(dir).args(["-c", "core.fsmonitor=false"]);
    cmd
}

fn project_oid(dir: &Path, spec: &str) -> Result<Option<String>> {
    let out = project_git(dir)
        .args(["rev-parse", "--verify", "-q", spec])
        .output()?;
    Ok(out
        .status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_owned()))
}

impl SnapshotManager {
    pub(super) fn git_input(&self, shadow: &Path, args: &[&str], data: &[u8]) -> Result<()> {
        let mut input = tempfile::tempfile_in(shadow)?;
        input.write_all(data)?;
        input.rewind()?;
        let out = self.git_cmd(shadow).args(args).stdin(input).output()?;
        if !out.status.success() {
            bail!(
                "git {args:?} failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            );
        }
        Ok(())
    }

    fn paths(&self, shadow: &Path, args: &[&str]) -> Result<BTreeSet<String>> {
        let raw = self.run_git(shadow, args)?;
        Ok(std::str::from_utf8(&raw)?
            .split_terminator('\0')
            .map(str::to_owned)
            .collect())
    }

    pub(super) fn prepare_index(&self, shadow: &Path) -> Result<bool> {
        let upgrade = !shadow.join("bounded-index").try_exists()?;
        if upgrade {
            // Old releases appended a permanent /path for each untracked file over 1 MiB.
            let path = shadow.join("info/exclude");
            let block = ALWAYS_LEFT_OUT.join("\n") + "\n";
            let old = fs::read_to_string(&path).unwrap_or_default();
            if let Some((prefix, tail)) = old.split_once(&block) {
                if !tail.is_empty() && tail.lines().all(|l| l.starts_with('/')) {
                    fs::write(path, format!("{prefix}{block}"))?;
                }
            } else {
                fs::write(path, format!("{old}\n{block}"))?;
            }
            // The snapshot is a byte-for-byte backup, not a checkout with project filters.
            fs::write(
                shadow.join("info/attributes"),
                "* -text -crlf -filter -ident -working-tree-encoding\n",
            )?;
        }
        let empty = !shadow.join("index").try_exists()?;
        if empty && shadow.join("objects/info/alternates").is_file() {
            if let Some(tree) = project_oid(&self.workdir, "HEAD:./")? {
                self.run_git(shadow, &["read-tree", &tree])?;
            }
        }
        Ok(upgrade || empty)
    }

    fn scan(&self, shadow: &Path, upgrade: bool) -> Result<Scan> {
        let private = fs::canonicalize(freehand_home())?;
        let private = private.strip_prefix(&self.workdir).ok();
        let mut scope = vec!["--"];
        let exclude;
        let mut ignored = BTreeSet::new();
        let mut remove = BTreeSet::new();
        if let Some(rel) = private {
            let rel = rel
                .to_str()
                .context("invalid private directory")?
                .replace(std::path::MAIN_SEPARATOR, "/");
            if rel.is_empty() {
                bail!("Cannot snapshot the Freehand home directory.");
            }
            let literal = format!(":(literal){rel}");
            remove.extend(self.paths(shadow, &["ls-files", "--cached", "-z", "--", &literal])?);
            ignored.insert(format!("{rel}/"));
            exclude = format!(":(exclude,literal){rel}");
            scope.push(&exclude);
        }
        let scan = |args: &[&str]| self.paths(shadow, &[args, &scope].concat());
        remove.extend(scan(&[
            "ls-files",
            "--cached",
            "--ignored",
            "--exclude-standard",
            "-z",
        ])?);
        ignored.extend(remove.iter().cloned());
        ignored.extend(scan(&[
            "ls-files",
            "--others",
            "--ignored",
            "--exclude-standard",
            "--directory",
            "-z",
        ])?);
        let mut changed = scan(&[
            "ls-files",
            "--modified",
            "--others",
            "--exclude-standard",
            "-z",
        ])?;
        if upgrade {
            for path in scan(&["ls-files", "--cached", "-z"])? {
                if is_download(&path)
                    || fs::symlink_metadata(self.workdir.join(&path))
                        .is_ok_and(|m| m.is_file() && m.len() > MAX_FILE_BYTES)
                {
                    changed.insert(path);
                }
            }
        }
        Ok(Scan {
            ignored,
            remove,
            changed,
        })
    }

    // hash-object -w normally skips objects found in the project's alternates, including
    // dangling blobs left by git reset. Write frozen inputs without alternates first.
    fn store_blobs<'a>(
        &self,
        shadow: &Path,
        objects: &Path,
        paths: impl ExactSizeIterator<Item = &'a PathBuf>,
    ) -> Result<String> {
        let count = paths.len();
        let out = self
            .git_cmd(shadow)
            .env("GIT_OBJECT_DIRECTORY", objects)
            .args(["hash-object", "-w", "--no-filters", "--"])
            .args(paths)
            .output()?;
        let hashes = String::from_utf8(out.stdout)?;
        if !out.status.success() || hashes.lines().count() != count {
            bail!("Could not store snapshot file objects.");
        }
        for oid in hashes.lines() {
            let rel = Path::new(&oid[..2]).join(&oid[2..]);
            let dest = shadow.join("objects").join(&rel);
            fs::create_dir_all(dest.parent().unwrap())?;
            match fs::hard_link(objects.join(rel), dest) {
                Ok(()) => (),
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => (),
                Err(e) => return Err(e.into()),
            }
        }
        Ok(hashes)
    }

    // Read and verify the actual contents before *any* checkout or deletion. Pin even
    // legacy borrowed blobs locally so a concurrent project GC cannot invalidate the plan.
    pub(super) fn prepare_restore_blob(&self, shadow: &Path, entry: &str, rel: &str) -> Result<()> {
        let oid = entry
            .split_whitespace()
            .last()
            .context("missing object id")?;
        let scratch = tempfile::Builder::new()
            .prefix("stage-")
            .tempdir_in(shadow)?;
        let input = scratch.path().join("blob");
        let out = self
            .git_cmd(shadow)
            .args(["cat-file", "blob", oid])
            .stdout(fs::File::create(&input)?)
            .output()?;
        if !out.status.success()
            || self
                .store_blobs(shadow, scratch.path(), std::iter::once(&input))?
                .trim()
                != oid
        {
            bail!("Missing or damaged snapshot for {rel}. Nothing was restored.");
        }
        Ok(())
    }

    pub(super) fn capture(
        &self,
        shadow: &Path,
        msg: &str,
        budget: u64,
        before: Option<&str>,
    ) -> Result<Capture> {
        self.capture_paths(shadow, msg, budget, None, before)
    }

    pub(super) fn capture_restore(
        &self,
        shadow: &Path,
        msg: &str,
        paths: &[String],
    ) -> Result<Capture> {
        let selected = paths.iter().map(String::as_str).collect();
        self.capture_paths(shadow, msg, MAX_TURN_BYTES, Some(&selected), None)
    }

    fn capture_paths(
        &self,
        shadow: &Path,
        msg: &str,
        budget: u64,
        paths: Option<&BTreeSet<&str>>,
        before: Option<&str>,
    ) -> Result<Capture> {
        let available = disk_free_bytes(shadow)?;
        check_space(available, 0)?;
        let upgrade = self.prepare_index(shadow)?;
        // A directory containing even one dotfile is not empty. In particular we never
        // skip a real repository based on status, timestamps, or the absence of edits by us.
        if paths.is_none() && fs::read_dir(&self.workdir)?.next().is_none() {
            if let Some(start) = before {
                if self.run_git(shadow, &["ls-tree", "-z", start])?.is_empty() {
                    return Ok(Capture {
                        commit: start.to_owned(),
                        ignored: Vec::new(),
                        bytes: 0,
                    });
                }
            }
            // A previous session may have populated the shared index. write-tree alone
            // is sufficient only in a freshly initialized repository.
            if shadow.join("index").try_exists()? {
                self.run_git(shadow, &["read-tree", "--empty"])?;
            }
            let commit = self.commit_snapshot(shadow, msg)?;
            if upgrade {
                fs::write(shadow.join("bounded-index"), [])?;
            }
            return Ok(Capture {
                commit,
                ignored: Vec::new(),
                bytes: 0,
            });
        }
        let Scan {
            mut ignored,
            mut remove,
            mut changed,
        } = self.scan(shadow, upgrade)?;
        // A restore only consults files in its plan. Leave unrelated user imports dirty for the next turn.
        if let Some(paths) = paths.filter(|_| !upgrade) {
            changed.retain(|name| paths.contains(name.trim_end_matches('/')));
        }
        if let Some(start) = before.filter(|_| changed.is_empty() && remove.is_empty() && !upgrade)
        {
            // A clean index may belong to a different chat. Verify it against this
            // turn's pinned tree, including gitlinks, before eliding the end commit.
            let equal = self
                .git_cmd(shadow)
                .args([
                    "diff-index",
                    "--cached",
                    "--quiet",
                    "--ignore-submodules=none",
                    start,
                    "--",
                ])
                .output()?
                .status
                .success();
            if equal {
                return Ok(Capture {
                    commit: start.to_owned(),
                    ignored: ignored.into_iter().collect(),
                    bytes: 0,
                });
            }
        }
        let scratch = tempfile::Builder::new()
            .prefix("stage-")
            .tempdir_in(shadow)?;
        let mut blobs = Vec::new();
        let mut updates = String::new();
        let mut bytes = 0;
        for name in changed {
            let rel = name.trim_end_matches('/');
            if remove.contains(rel) {
                continue;
            }
            let source = self.workdir.join(rel);
            let meta = match fs::symlink_metadata(&source) {
                Ok(m) => m,
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
                    ) =>
                {
                    remove.insert(rel.to_owned());
                    continue;
                }
                Err(e) => return Err(e.into()),
            };
            // Never descend into a linked directory or through an old path now owned by a nested repository.
            if let Some(parent) = source.parent() {
                if fs::canonicalize(parent)? != parent {
                    bail!("Cannot snapshot through a link: {rel}");
                }
                if parent
                    .ancestors()
                    .take_while(|p| *p != self.workdir)
                    .any(|p| p.join(".git").symlink_metadata().is_ok())
                {
                    remove.insert(rel.to_owned());
                    continue;
                }
            }
            if meta.is_dir() {
                remove.insert(rel.to_owned());
                if source.join(".git").try_exists()? {
                    if let Some(head) = project_oid(&source, "HEAD")? {
                        updates.push_str(&format!("160000 {head}\t{rel}\0"));
                    } else {
                        ignored.insert(format!("{rel}/"));
                    }
                }
                continue;
            }
            if (!meta.is_file() && !meta.is_symlink())
                || is_download(rel)
                || meta.len() > MAX_FILE_BYTES
            {
                remove.insert(rel.to_owned());
                ignored.insert(rel.to_owned());
                continue;
            }
            if meta.len() > budget - bytes {
                bail!(SnapshotLimit::Budget);
            }
            check_space(available, 2 * (bytes + meta.len()))?;
            let target = scratch.path().join(blobs.len().to_string());
            if let Some(mode) = copy_blob(&source, &meta, &target)? {
                bytes += meta.len();
                blobs.push((target, mode, rel.to_owned()));
            } else {
                remove.insert(rel.to_owned());
                ignored.insert(rel.to_owned());
            }
        }
        check_space(disk_free_bytes(shadow)?, bytes)?;
        let objects = scratch.path().join("objects");
        fs::create_dir(&objects)?;
        // The staging paths are numeric siblings. Bound the argv size for deep profiles,
        // not every batch to 64 Git invocations' worth of tiny file names.
        let path_bytes = scratch.path().as_os_str().len() + 32;
        let batch = (64 * 1024 / path_bytes).clamp(1, 512);
        for chunk in blobs.chunks(batch) {
            let hashes =
                self.store_blobs(shadow, &objects, chunk.iter().map(|(path, _, _)| path))?;
            for ((_, mode, rel), oid) in chunk.iter().zip(hashes.lines()) {
                updates.push_str(&format!("{mode} {oid}\t{rel}\0"));
            }
        }
        if !remove.is_empty() {
            let list = remove.into_iter().collect::<Vec<_>>().join("\0") + "\0";
            self.git_input(
                shadow,
                &["update-index", "--force-remove", "-z", "--stdin"],
                list.as_bytes(),
            )?;
        }
        if !updates.is_empty() {
            self.git_input(
                shadow,
                &["update-index", "-z", "--index-info"],
                updates.as_bytes(),
            )?;
        }
        if upgrade || !blobs.is_empty() {
            // Refresh stat data only. Files that changed during staging stay dirty for the next scan.
            let _ = self
                .git_cmd(shadow)
                .args(["update-index", "-q", "--refresh", "--ignore-submodules"])
                .output();
        }
        if upgrade {
            fs::write(shadow.join("bounded-index"), [])?;
        }
        let commit = self.commit_snapshot(shadow, msg)?;
        Ok(Capture {
            commit,
            bytes,
            ignored: ignored.into_iter().collect(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn disk_reserve_covers_staging_and_object_space() {
        assert!(check_space(512 * MIB - 1, 0).is_err());
        assert!(check_space(512 * MIB, 1).is_err());
        assert!(check_space(514 * MIB, 2 * MIB).is_ok());
    }

    #[test]
    fn file_growing_after_stat_is_not_staged() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let file = dir.path().join("growing");
        fs::write(&file, "x")?;
        let meta = fs::metadata(&file)?;
        fs::File::create(&file)?.set_len(11 * MIB)?;
        let dest = dir.path().join("copy");
        assert!(copy_blob(&file, &meta, &dest)?.is_none());
        assert_eq!(fs::metadata(dest)?.len(), 2);
        Ok(())
    }
}
