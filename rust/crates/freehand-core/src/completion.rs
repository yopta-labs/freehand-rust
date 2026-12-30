//! Extra directories are file-name suggestions only, never project or trust roots.
use crate::config::{find_git_root, freehand_home, UserConfig};
use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;

fn project(cwd: &Path) -> Result<PathBuf> {
    let here = cwd
        .canonicalize()
        .context("Open a project to manage additional folders.")?;
    if !here.is_dir() || here.starts_with(freehand_home().join("workspaces")) {
        bail!("Open a project to manage additional folders.");
    }
    Ok(find_git_root(&here).unwrap_or(here))
}

fn saved(cfg: &UserConfig, root: &Path) -> Vec<PathBuf> {
    let Some(paths) = cfg
        .extra
        .get("additional_directories")
        .and_then(|v| v.get(root.to_string_lossy().as_ref()))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    paths
        .iter()
        .filter_map(Value::as_str)
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && seen.insert(p.clone()))
        .collect()
}

pub fn directories(cwd: &Path) -> Vec<PathBuf> {
    project(cwd)
        .map(|p| saved(&UserConfig::load(), &p))
        .unwrap_or_default()
}

pub fn change_directory(cwd: &Path, raw: &str, remove: bool) -> Result<Vec<PathBuf>> {
    let root = project(cwd)?;
    let raw = raw.trim();
    let raw = ['\'', '"']
        .into_iter()
        .find_map(|quote| raw.strip_prefix(quote)?.strip_suffix(quote))
        .unwrap_or(raw);
    if raw.is_empty() || raw.chars().any(char::is_control) {
        bail!("Choose a folder.");
    }
    let path = if let Ok(rest) = Path::new(raw).strip_prefix("~") {
        dirs::home_dir().context("No home directory")?.join(rest)
    } else if raw.starts_with('~') {
        bail!("Use ~ only for your own home folder.");
    } else {
        cwd.canonicalize()?.join(raw)
    };
    let mut exact = PathBuf::new();
    for component in path.components() {
        if component == Component::ParentDir {
            exact.pop();
        } else {
            exact.push(component);
        }
    }
    let target = match path.canonicalize() {
        Ok(path) => path,
        Err(_) if remove => exact.clone(),
        Err(_) => bail!("That path is not a folder."),
    };
    if !remove && !target.is_dir() {
        bail!("That path is not a folder.");
    }
    if !remove && target == root {
        bail!("That is already the project folder.");
    }
    let lease = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(freehand_home().join("directories.lock"))?;
    lease.lock()?;
    let mut cfg = UserConfig::try_load()?;
    let mut paths = saved(&cfg, &root);
    if remove {
        // A saved path may now be a symlink to another saved folder. Remove the exact entry first.
        let entry = if paths.contains(&exact) {
            exact
        } else {
            target
        };
        paths.retain(|p| *p != entry);
    } else if !paths.contains(&target) {
        paths.push(target);
    }
    let key = root.to_string_lossy().to_string();
    let folders = cfg
        .extra
        .entry("additional_directories")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("Invalid additional_directories setting")?;
    if paths.is_empty() {
        folders.remove(&key);
    } else {
        folders.insert(key, json!(paths));
    }
    cfg.save()?;
    Ok(paths)
}

pub fn collect_project_files(cwd: &Path, query: &str) -> Vec<String> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();
    let cwd = cwd.canonicalize().unwrap_or_else(|_| cwd.to_owned());
    let query = query.to_lowercase();
    let extras = directories(&cwd);
    for root in std::iter::once(&cwd).chain(extras.iter()) {
        if root != &cwd && (!root.is_dir() || root.canonicalize().as_ref().ok() != Some(root)) {
            continue;
        }
        let mut hits = 0;
        let mut add = |file: &str| {
            if file.is_empty() || file.chars().any(char::is_control) {
                return false;
            }
            let full = root.join(file);
            let path = full
                .strip_prefix(&cwd)
                .unwrap_or(&full)
                .to_string_lossy()
                .into_owned();
            if (query.is_empty() || path.to_lowercase().contains(&query)) && seen.insert(full) {
                files.push(path);
                hits += 1;
            }
            hits >= 10_000
        };
        if let Ok(out) = crate::snapshots::project_git(root)
            .args([
                "ls-files",
                "-z",
                "--cached",
                "--others",
                "--exclude-standard",
            ])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .output()
        {
            if out.status.success() {
                for name in String::from_utf8_lossy(&out.stdout).split('\0') {
                    if add(name) {
                        break;
                    }
                }
                continue;
            }
        }
        let mut fallback = Vec::new();
        walk_dir_files(root, root, 0, &mut fallback);
        for name in fallback {
            add(&name);
        }
    }
    files.sort();
    files
}

fn walk_dir_files(root: &Path, cur: &Path, depth: usize, out: &mut Vec<String>) {
    if depth > 7 || out.len() >= 5_000 {
        return;
    }
    let Ok(entries) = fs::read_dir(cur) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= 5_000 {
            break;
        }
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if matches!(
            name_str.as_ref(),
            ".git"
                | "target"
                | "node_modules"
                | ".venv"
                | "venv"
                | "__pycache__"
                | ".mypy_cache"
                | ".pytest_cache"
                | ".DS_Store"
        ) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            walk_dir_files(root, &path, depth + 1, out);
        } else if meta.is_file() {
            if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.to_string_lossy().replace('\\', "/"));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn added_folders_are_scoped_to_the_repo_and_never_grant_trust() -> Result<()> {
        let _guard = crate::tests::env_lock().lock().await;
        let tmp = tempfile::tempdir()?;
        std::env::set_var("FREEHAND_HOME", tmp.path().join("profile"));
        let backend = tmp.path().join("backend");
        let project = backend.join("src");
        let other = tmp.path().join("other repo");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(backend.join(".git"))?;
        fs::create_dir_all(other.join("lib"))?;
        fs::write(other.join("lib/main.ts"), "")?;
        fs::write(other.join("AGENTS.md"), "unrelated")?;
        assert!(change_directory(&project, "..", false).is_err());
        assert!(change_directory(&project, "../../missing", false).is_err());
        change_directory(&project, "'../../other repo'", false)?;
        assert_eq!(change_directory(&backend, "../other repo", false)?.len(), 1);
        assert!(directories(&other).is_empty());
        let names = collect_project_files(&project, "main.ts");
        assert_eq!(
            names,
            [other.canonicalize()?.join("lib/main.ts").to_string_lossy()]
        );
        assert!(UserConfig::try_load()?.projects.is_empty());
        let renamed = tmp.path().join("moved");
        fs::rename(&other, &renamed)?;
        assert!(collect_project_files(&project, "main.ts").is_empty());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(&renamed, &other)?;
            assert!(collect_project_files(&project, "main.ts").is_empty());
            change_directory(&backend, "../moved", false)?;
            assert_eq!(
                change_directory(&backend, "../other repo", true)?,
                [renamed.canonicalize()?]
            );
            fs::remove_file(&other)?;
            fs::rename(&renamed, &other)?;
            assert!(change_directory(&backend, "../moved", true)?.is_empty());
        }
        Ok(())
    }
}
