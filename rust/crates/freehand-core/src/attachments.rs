//! Bind uploads before journal replay, so removing one turn cannot shift images to another.
use anyhow::{Context, Result};
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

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
    let images_dir = base_folder.join("images");
    let (ext, _) = detect_image_ext_and_mime(bytes)
        .ok_or_else(|| anyhow::anyhow!("Unsupported image format"))?;
    fs::create_dir_all(&images_dir)?;
    if !fs::symlink_metadata(&images_dir)?.is_dir() {
        anyhow::bail!("Invalid image storage directory");
    }

    let mut max_num = 0u32;
    if let Ok(rd) = fs::read_dir(&images_dir) {
        for entry in rd.flatten() {
            if let Some(stem) = entry.path().file_stem().and_then(|s| s.to_str()) {
                if stem.chars().all(|c| c.is_ascii_digit()) {
                    if let Ok(n) = stem.parse::<u32>() {
                        max_num = max_num.max(n);
                    }
                }
            }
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
        let bytes = fs::read(file).ok()?;
        if let Some(expected) = &self.sha256 {
            if &hex::encode(Sha256::digest(&bytes)) != expected {
                return None;
            }
        }
        Some(bytes)
    }
}

pub(crate) fn capture(dir: &Path, urls: &[String]) -> Result<Vec<Picture>> {
    urls.iter()
        .map(|url| {
            let (_, encoded) = url.split_once(";base64,").context("Invalid inline image")?;
            let bytes = base64::engine::general_purpose::STANDARD.decode(encoded)?;
            Ok(Picture {
                name: store_session_image(dir, &bytes)?,
                sha256: Some(hex::encode(Sha256::digest(bytes))),
            })
        })
        .collect()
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
                .filter(|pic| is_valid_picture_filename(&pic.name))
                .collect();
        }
        // Pre-binding uploads are numbered from 1. A gap means missing, never the next filename.
        let files = self.legacy.get_or_insert_with(|| {
            fs::read_dir(self.dir.join("images"))
                .into_iter()
                .flatten()
                .flatten()
                .filter_map(|entry| {
                    let name = entry.file_name().into_string().ok()?;
                    if !is_valid_picture_filename(&name) {
                        return None;
                    }
                    let number = name.split_once('.')?.0.parse().ok()?;
                    Some((number, name))
                })
                .collect()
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
