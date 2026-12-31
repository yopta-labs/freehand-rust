//! Local Markdown illustrations belong to a reply, not to the current contents of a checkout.
//! Keep them separate from user attachments and the transcript sent to the model.
use crate::config::write_atomic_0600;
use crate::transcript::{image_mime, verified_image_blob};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::Read;
use std::path::Path;
use std::sync::LazyLock;

const MAX_IMAGE: u64 = 20_000_000;
const MAX_SESSION: u64 = 256 * 1024 * 1024;

fn load_source(src: &str, session: &Path, workdir: &Path) -> Option<Vec<u8>> {
    let path = if src.starts_with("file:") {
        url::Url::parse(src).ok()?.to_file_path().ok()?
    } else {
        if src.contains("://") || src.starts_with("data:") {
            return None;
        }
        let decoded = urlencoding::decode(src).ok()?;
        let path = Path::new(decoded.as_ref());
        let project = workdir.join(path);
        if project.exists() {
            project
        } else {
            session.join(path)
        }
    }
    .canonicalize()
    .ok()?;
    if ![workdir, session, &std::env::temp_dir(), Path::new("/tmp")]
        .iter()
        .any(|base| base.canonicalize().is_ok_and(|base| path.starts_with(base)))
    {
        return None;
    }
    let meta = fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > MAX_IMAGE {
        return None;
    }
    let mut bytes = Vec::new();
    fs::File::open(path)
        .ok()?
        .take(MAX_IMAGE + 1)
        .read_to_end(&mut bytes)
        .ok()?;
    image_mime(&bytes)?;
    (bytes.len() <= MAX_IMAGE as usize).then_some(bytes)
}

pub fn read(session: &Path, digest: &str) -> Option<(Vec<u8>, &'static str)> {
    let bytes = verified_image_blob(&session.join("media"), digest)?;
    let mime = image_mime(&bytes)?;
    Some((bytes, mime))
}

pub(crate) fn capture(session: &Path, workdir: &Path, text: &str) -> Value {
    static IMAGE: LazyLock<regex::Regex> =
        LazyLock::new(|| regex::Regex::new(r"`[^`]*`|!\[[^\]\n]*\]\(([^\s)]+)\)").unwrap());
    let mut images = Map::new();
    let dir = session.join("media");
    let mut remaining = None;
    let mut fence = None;
    let mut attempts = 0;
    for line in text.lines() {
        let trimmed = line.trim_start();
        if let Some(marker) = fence {
            if trimmed.starts_with(marker) {
                fence = None;
            }
            continue;
        }
        fence = ["```", "~~~"].into_iter().find(|m| trimmed.starts_with(m));
        if fence.is_some() || !line.contains("![") {
            continue;
        }
        for hit in IMAGE.captures_iter(line) {
            let Some(path) = hit.get(1).map(|p| p.as_str()) else {
                continue;
            };
            if path.len() > 4096 || images.contains_key(path) {
                continue;
            }
            attempts += 1;
            if attempts > 64 {
                return Value::Object(images);
            }
            let Some(bytes) = load_source(path, session, workdir) else {
                continue;
            };
            let digest = hex::encode(Sha256::digest(&bytes));
            let budget = remaining.get_or_insert_with(|| {
                let _ = fs::create_dir(&dir);
                if !fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir()) {
                    return 0;
                }
                let Ok(entries) = fs::read_dir(&dir) else {
                    return 0;
                };
                entries.flatten().fold(MAX_SESSION, |left, item| {
                    left.saturating_sub(fs::symlink_metadata(item.path()).map_or(0, |m| m.len()))
                })
            });
            if read(session, &digest).is_none() {
                if *budget < bytes.len() as u64
                    || write_atomic_0600(&dir.join(&digest), &bytes).is_err()
                {
                    continue;
                }
                *budget -= bytes.len() as u64;
            }
            images.insert(path.into(), Value::String(digest));
        }
    }
    Value::Object(images)
}

// Pre-0.0.9 journals are append-only too. Identify identical replies at different offsets independently.
pub fn for_event(session: &Path, offset: usize, event: &Value) -> Value {
    if let Some(images) = event.get("reply_images") {
        return images.clone();
    }
    let text = event["text"].as_str().unwrap_or_default();
    if !text.contains("![") {
        return Value::Null;
    }
    let dir = session.join("media");
    let id = hex::encode(Sha256::digest(text));
    let index = dir.join(format!("{offset}-{id}.json"));
    if fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
        && fs::symlink_metadata(&index).is_ok_and(|m| m.is_file() && m.len() <= 1024 * 1024)
    {
        if let Some(map) = crate::session::read_optional_json::<Value>(&index)
            .ok()
            .flatten()
        {
            return map;
        }
    }
    let config = crate::session::read_optional_json::<Value>(&session.join("config.json"))
        .ok()
        .flatten()
        .unwrap_or_default();
    let workdir = config["workdir"].as_str().map(Path::new).unwrap_or(session);
    let images = capture(session, workdir, text);
    if images.as_object().is_some_and(|m| !m.is_empty())
        && fs::symlink_metadata(&dir).is_ok_and(|m| m.is_dir())
    {
        let _ = write_atomic_0600(&index, images.to_string().as_bytes());
    }
    images
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn immutable_and_deduplicated_including_after_overwrite() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let file = root.join("x y.gif");
        let text = "`![ignored](x%20y.gif)`\n```\n![ignored](x%20y.gif)\n```";
        fs::write(&file, b"GIF89a1").unwrap();
        assert_eq!(capture(root, root, text), serde_json::json!({}));
        let take = || {
            capture(root, root, "![chart](x%20y.gif)")["x%20y.gif"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let a = take();
        assert_eq!(a, take());
        fs::write(&file, b"GIF89a2").unwrap();
        let b = take();
        assert_ne!(a, b);
        assert_eq!(fs::read_dir(root.join("media")).unwrap().count(), 2);
        assert_eq!(read(root, &a).unwrap().0, b"GIF89a1");
        fs::write(root.join("media").join(&a), b"GIF89a2").unwrap();
        assert!(read(root, &a).is_none());
        assert!(read(root, "../config.json").is_none());
    }
}
