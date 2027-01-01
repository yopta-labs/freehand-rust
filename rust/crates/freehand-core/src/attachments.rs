//! Bind uploads before journal replay, so removing one turn cannot shift images to another.
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::path::Path;

pub const MAX_IMAGE_BYTES: usize = 4_000_000;

pub fn detect_image_ext_and_mime(bytes: &[u8]) -> Option<(&'static str, &'static str)> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some((".png", "image/png"))
    } else if bytes.starts_with(b"\xff\xd8\xff") {
        Some((".jpg", "image/jpeg"))
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some((".gif", "image/gif"))
    } else if bytes.len() >= 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some((".webp", "image/webp"))
    } else {
        None
    }
}

pub fn is_valid_picture_filename(name: &str) -> bool {
    let Some((stem, ext)) = name.split_once('.') else {
        return false;
    };
    (4..=10).contains(&stem.len())
        && stem.chars().all(|c| c.is_ascii_digit())
        && matches!(ext, "png" | "jpg" | "gif" | "webp")
}

pub fn store_session_image(base_folder: &Path, bytes: &[u8]) -> anyhow::Result<String> {
    let reserved = UploadLog::load(base_folder, None)?.reserved;
    store_after(base_folder, bytes, reserved)
}

fn store_after(base_folder: &Path, bytes: &[u8], reserved: u32) -> Result<String> {
    let images_dir = base_folder.join("images");
    let (ext, _) = detect_image_ext_and_mime(bytes)
        .ok_or_else(|| anyhow::anyhow!("Unsupported image format"))?;
    fs::create_dir_all(&images_dir)?;
    if !fs::symlink_metadata(&images_dir)?.is_dir() {
        anyhow::bail!("Invalid image storage directory");
    }

    let mut max_num = reserved;
    for entry in fs::read_dir(&images_dir)? {
        if let Some(n) = entry?
            .path()
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|stem| stem.parse::<u32>().ok())
        {
            max_num = max_num.max(n);
        }
    }

    let mut number = max_num
        .checked_add(1)
        .ok_or_else(|| anyhow::anyhow!("Too many images"))?;
    loop {
        let fname = format!("{number:04}{ext}");
        let fpath = images_dir.join(&fname);
        let mut options = OpenOptions::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.write(true).create_new(true).open(&fpath) {
            Ok(mut f) => {
                if let Err(err) = f.write_all(bytes) {
                    drop(f);
                    let _ = fs::remove_file(fpath);
                    return Err(err.into());
                }
                return Ok(fname);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                number = number
                    .checked_add(1)
                    .ok_or_else(|| anyhow::anyhow!("Too many images"))?;
            }
            Err(e) => return Err(e.into()),
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone)]
pub struct Picture {
    pub name: String,
    #[serde(default)]
    pub sha256: Option<String>,
}

impl Picture {
    pub(crate) fn read(&self, dir: &Path, limit: u64) -> Option<Vec<u8>> {
        let folder = dir.join("images");
        if !fs::symlink_metadata(&folder).ok()?.is_dir() || !is_valid_picture_filename(&self.name) {
            return None;
        }
        let file = folder.join(&self.name);
        let meta = fs::symlink_metadata(&file).ok()?;
        if !meta.is_file() || meta.len() > limit {
            return None;
        }
        let mut options = OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        let file = options.open(file).ok()?;
        if !file.metadata().ok()?.is_file() {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(limit.saturating_add(1))
            .read_to_end(&mut bytes)
            .ok()?;
        if bytes.len() as u64 > limit {
            return None;
        }
        if let Some(expected) = &self.sha256 {
            if &hex::encode(Sha256::digest(&bytes)) != expected {
                return None;
            }
        }
        Some(bytes)
    }
}

pub(crate) fn capture(dir: &Path, urls: &[String]) -> Result<Vec<Picture>> {
    if urls.is_empty() {
        return Ok(Vec::new());
    }
    let reserved = UploadLog::load(dir, None)?.reserved;
    urls.iter()
        .map(|url| {
            let (_, encoded) = url.split_once(";base64,").context("Invalid inline image")?;
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)?;
            Ok(Picture {
                name: store_after(dir, &bytes, reserved)?,
                sha256: Some(hex::encode(Sha256::digest(bytes))),
            })
        })
        .collect()
}

// Parse only upload metadata, not tool output. The numbering is chronological even across
// rewinds, whereas the requested turn must come from the *active* conversation.
#[derive(Deserialize)]
struct Record {
    kind: String,
    images: Option<usize>,
    attachments: Option<Value>,
    users: Option<usize>,
    queued: Option<bool>,
    context_only: Option<bool>,
    operation: Option<String>,
}

#[derive(Default, Serialize)]
pub(crate) struct TurnUploads {
    pub operation: Option<String>,
    pub count: usize,
    pub pictures: Vec<Picture>,
}

#[derive(Default)]
struct UploadLog {
    reserved: u32,
    legacy: Vec<std::ops::RangeInclusive<usize>>,
    bound: BTreeMap<usize, Option<Picture>>,
    turn: TurnUploads,
}

fn number(name: &str) -> Option<usize> {
    is_valid_picture_filename(name).then_some(())?;
    name.split_once('.')?.0.parse().ok()
}

impl UploadLog {
    fn load(dir: &Path, target: Option<usize>) -> Result<Self> {
        let mut log = Self::default();
        let mut cursor = 0usize;
        let mut turns = 0;
        crate::session::read_jsonl(&dir.join("log/journal.jsonl"), |ev: Record| {
            if ev.kind == "rewind" {
                turns = turns.min(ev.users.unwrap_or(0));
                if target.is_some_and(|n| n >= turns) {
                    log.turn = TurnUploads::default();
                }
            }
            if ev.kind != "user" {
                return;
            }
            let count = ev.images.unwrap_or(0);
            let mut pictures = Vec::new();
            if let Some(bound) = ev.attachments {
                for pic in serde_json::from_value::<Vec<Picture>>(bound)
                    .unwrap_or_default()
                    .into_iter()
                    .take(count)
                {
                    let Some(n) = number(&pic.name) else { continue };
                    // A reused number cannot identify two uploads, even with different extensions.
                    let binding = pic.sha256.is_some().then_some(pic.clone());
                    log.bound
                        .entry(n)
                        .and_modify(|p| *p = None)
                        .or_insert(binding);
                    pictures.push(pic);
                }
            } else if count > 0 {
                log.legacy
                    .push(cursor.saturating_add(1)..=cursor.saturating_add(count));
            }
            cursor = cursor.saturating_add(count);
            if ev.queued != Some(true) && ev.context_only != Some(true) {
                if target == Some(turns) {
                    log.turn = TurnUploads {
                        operation: ev.operation,
                        count,
                        pictures,
                    };
                }
                turns += 1;
            }
        })?;
        let last = log.bound.keys().next_back().copied().unwrap_or(0);
        log.reserved = u32::try_from(cursor.max(last)).context("Too many images")?;
        Ok(log)
    }

    fn legacy_files(&self, dir: &Path) -> BTreeMap<usize, String> {
        let mut files = BTreeMap::new();
        for entry in fs::read_dir(dir.join("images"))
            .into_iter()
            .flatten()
            .flatten()
        {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some(n) = number(&name) else { continue };
            if !self.bound.contains_key(&n) {
                files.entry(n).and_modify(String::clear).or_insert(name);
            }
        }
        files.retain(|_, name| !name.is_empty());
        files
    }
}

pub(crate) fn turn_uploads(dir: &Path, n: usize) -> Result<TurnUploads> {
    let mut log = UploadLog::load(dir, Some(n))?;
    log.turn.pictures.retain(|pic| {
        number(&pic.name).is_some_and(|idx| matches!(log.bound.get(&idx), Some(Some(_))))
    });
    Ok(log.turn)
}

/// The name alone is not authority to send a file. Legacy uploads have no digest and
/// may be displayed in their original slot, but need to be chosen again before sending.
pub fn read_upload(dir: &Path, name: &str, limit: u64, for_send: bool) -> Option<Vec<u8>> {
    let n = number(name)?;
    let log = UploadLog::load(dir, None).ok()?;
    if let Some(binding) = log.bound.get(&n) {
        return binding
            .as_ref()
            .filter(|pic| pic.name == name)?
            .read(dir, limit);
    }
    if for_send || !log.legacy.iter().any(|range| range.contains(&n)) {
        return None;
    }
    let name = log
        .legacy_files(dir)
        .remove(&n)
        .filter(|file| file == name)?;
    Picture { name, sha256: None }.read(dir, limit)
}

pub struct Index<'a> {
    dir: &'a Path,
    legacy: Option<BTreeMap<usize, String>>,
}

impl<'a> Index<'a> {
    pub fn new(dir: &'a Path) -> Self {
        Self { dir, legacy: None }
    }

    pub fn for_event(&mut self, event: &Value, before: usize) -> Vec<Picture> {
        let count = event["images"].as_u64().unwrap_or_default() as usize;
        if count == 0 {
            return Vec::new();
        }
        if let Some(bound) = event.get("attachments") {
            let Ok(pics) = serde_json::from_value::<Vec<Picture>>(bound.clone()) else {
                return Vec::new();
            };
            return pics
                .into_iter()
                .take(count)
                .filter(|pic| is_valid_picture_filename(&pic.name) && pic.sha256.is_some())
                .collect();
        }
        // Pre-binding uploads are numbered from 1. A gap means missing, never the next filename.
        let files = self.legacy.get_or_insert_with(|| {
            UploadLog::load(self.dir, None)
                .map(|log| log.legacy_files(self.dir))
                .unwrap_or_default()
        });
        files
            .range(before.saturating_add(1)..=before.saturating_add(count))
            .map(|(_, name)| Picture {
                name: name.clone(),
                sha256: None,
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_slots_never_alias_explicit_bindings_or_ambiguous_extensions() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        fs::create_dir(dir.join("log"))?;
        fs::create_dir(dir.join("images"))?;
        let old = json!({"kind":"user","images":2});
        let data = b"GIF89a";
        let digest = hex::encode(Sha256::digest(data));
        let new =
            json!({"kind":"user","images":1,"attachments":[{"name":"0001.gif","sha256":digest}]});
        fs::write(dir.join("log/journal.jsonl"), format!("{old}\n{new}\n"))?;
        fs::write(dir.join("images/0001.gif"), data)?;
        fs::write(dir.join("images/0002.gif"), data)?;
        fs::write(dir.join("images/0002.jpg"), b"\xff\xd8\xff")?;
        let mut index = Index::new(dir);
        assert!(index.for_event(&old, 0).is_empty());
        assert_eq!(index.for_event(&new, 2)[0].read(dir, 64).unwrap(), data);
        assert!(read_upload(dir, "0002.gif", 64, false).is_none());
        assert_eq!(read_upload(dir, "0001.gif", 64, true).unwrap(), data);
        assert_eq!(store_session_image(dir, b"\xff\xd8\xff")?, "0004.jpg");
        Ok(())
    }
}
