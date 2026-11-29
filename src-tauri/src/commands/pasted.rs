//! Pasted images (RatKnight fork).
//!
//! Upstream put a pasted image into the prompt as a base64 `data:` URL.
//! Claude Code can't read those, and a screenshot is larger than Linux allows
//! for one command-line argument, so sending failed. Instead the page hands
//! the bytes to Rust, which checks they are an image, saves them under
//! `~/.cache/opcode-rat/pasted/<sha256>.<ext>` and returns that path for the
//! prompt. Chats get a read-only rule for that one folder (see
//! `permissions::apply_args`).

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use base64::Engine;
use sha2::{Digest, Sha256};

const MAX_BYTES: usize = 20 * 1024 * 1024;
const KEEP_FOR: Duration = Duration::from_secs(14 * 24 * 3600);

/// Folder pasted images are saved in (created on first use).
pub fn paste_dir() -> Option<PathBuf> {
    let cache = dirs::cache_dir()?;
    std::fs::create_dir_all(&cache).ok()?;
    private_dir(&cache.canonicalize().ok()?)
}

/// `<cache>/opcode-rat/pasted`, refused if a symlink leads anywhere else:
/// chats get a read rule for it and old files in it are deleted.
fn private_dir(cache: &Path) -> Option<PathBuf> {
    let dir = cache.join("opcode-rat").join("pasted");
    std::fs::create_dir_all(&dir).ok()?;
    if dir.canonicalize().ok()? != dir {
        log::warn!("Not using {}: it is a link to somewhere else", dir.display());
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
    }
    Some(dir)
}

/// A name this module creates: `<64 hex>.<ext>` or a leftover temp file.
fn our_file(name: &str) -> bool {
    name.starts_with(".tmp-")
        || name.split_once('.').is_some_and(|(hash, ext)| {
            hash.len() == 64
                && hash.chars().all(|c| c.is_ascii_hexdigit())
                && matches!(ext, "png" | "jpg" | "gif" | "webp")
        })
}

/// File extension for supported image bytes, judged by content, not by
/// whatever type the page claims.
fn image_ext(bytes: &[u8]) -> Option<&'static str> {
    if bytes.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("png")
    } else if bytes.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("jpg")
    } else if bytes.starts_with(b"GIF87a") || bytes.starts_with(b"GIF89a") {
        Some("gif")
    } else if bytes.len() > 12 && &bytes[0..4] == b"RIFF" && &bytes[8..12] == b"WEBP" {
        Some("webp")
    } else {
        None
    }
}

fn remove_old(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let now = SystemTime::now();
    for e in entries.flatten() {
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > KEEP_FOR);
        let ours = e.file_name().to_str().is_some_and(our_file);
        if old && ours && e.file_type().is_ok_and(|t| t.is_file()) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Save a pasted image (base64, optionally as a `data:` URL) and return its
/// absolute path.
#[tauri::command]
pub async fn save_pasted_image(data: String) -> Result<String, String> {
    let b64 = match data.split_once(";base64,") {
        Some((head, rest)) if head.starts_with("data:image/") => rest,
        Some(_) => return Err("Only images can be pasted.".into()),
        None => data.as_str(),
    };
    if b64.len() > MAX_BYTES / 3 * 4 + 4 {
        return Err("That image is too large to paste (limit 20 MB).".into());
    }
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(b64.trim())
        .map_err(|_| "The pasted image couldn't be read.".to_string())?;
    let ext = image_ext(&bytes).ok_or("Only PNG, JPEG, GIF and WebP images can be pasted.")?;

    tokio::task::spawn_blocking(move || {
        let dir = paste_dir().ok_or("Couldn't create the pasted-images folder.")?;
        remove_old(&dir);
        let name = format!("{:x}.{ext}", Sha256::digest(&bytes));
        let path = dir.join(name);
        if !path.exists() {
            let tmp = dir.join(format!(".tmp-{}", uuid::Uuid::new_v4()));
            std::fs::write(&tmp, &bytes).map_err(|e| format!("Couldn't save the image: {e}"))?;
            std::fs::rename(&tmp, &path).map_err(|e| format!("Couldn't save the image: {e}"))?;
        }
        Ok(path.display().to_string())
    })
    .await
    .map_err(|e| e.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_images_by_content() {
        assert_eq!(image_ext(b"\x89PNG\r\n\x1a\nrest"), Some("png"));
        assert_eq!(image_ext(&[0xFF, 0xD8, 0xFF, 0xE0]), Some("jpg"));
        assert_eq!(image_ext(b"RIFF\0\0\0\0WEBPVP8 "), Some("webp"));
        assert_eq!(image_ext(b"#!/bin/sh\n"), None);
        assert_eq!(image_ext(b"<svg"), None);
    }

    #[test]
    fn only_deletes_its_own_names_and_refuses_links() {
        assert!(our_file(&format!("{}.png", "a".repeat(64))) && our_file(".tmp-x"));
        assert!(!our_file(".bashrc") && !our_file("photo.png"));
        let root = tempfile::tempdir().unwrap();
        let root = root.path().canonicalize().unwrap();
        assert!(private_dir(&root).is_some());
        std::fs::remove_dir(root.join("opcode-rat/pasted")).unwrap();
        std::os::unix::fs::symlink("/tmp", root.join("opcode-rat/pasted")).unwrap();
        assert!(private_dir(&root).is_none());
    }
}
