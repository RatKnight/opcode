//! Backend-side security checks (RatKnight fork).
//!
//! Upstream trusted every path, id and setting the webview sent. Here the
//! backend enforces:
//! - file access only inside `~/.claude` and approved project folders;
//! - ids used in paths are plain names, never `..` or separators;
//! - changes that can lead to code running (hooks, MCP servers, Claude
//!   settings, the Claude binary path, full-access mode) are confirmed in a
//!   native dialog shown from Rust, which page script cannot fake or click.

use std::collections::HashSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

use tauri::{AppHandle, Manager, Runtime};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};

/// Longest text shown in a confirmation dialog before it is cut short.
const DIALOG_TEXT_LIMIT: usize = 1500;

/// Ask the user in a native dialog. Returns true only if they pick `ok_label`.
pub async fn confirm<R: Runtime>(
    app: &AppHandle<R>,
    title: &str,
    message: &str,
    ok_label: &str,
) -> bool {
    let mut text = message.to_string();
    if text.chars().count() > DIALOG_TEXT_LIMIT {
        text = text.chars().take(DIALOG_TEXT_LIMIT).collect::<String>() + "\n… (truncated)";
    }
    let app = app.clone();
    let title = title.to_string();
    let ok = ok_label.to_string();
    tokio::task::spawn_blocking(move || {
        app.dialog()
            .message(text)
            .title(title)
            .kind(MessageDialogKind::Warning)
            .buttons(MessageDialogButtons::OkCancelCustom(ok, "Cancel".to_string()))
            .blocking_show()
    })
    .await
    .unwrap_or(false)
}

/// Like [`confirm`], but returns an error the UI can show when declined.
pub async fn require_confirm<R: Runtime>(
    app: &AppHandle<R>,
    title: &str,
    message: &str,
    ok_label: &str,
) -> Result<(), String> {
    if confirm(app, title, message, ok_label).await {
        Ok(())
    } else {
        Err("Cancelled: not approved in the confirmation dialog.".to_string())
    }
}

/// A single path component used to build file names: letters, digits, `.`, `_`, `-`.
pub fn validate_id(kind: &str, value: &str) -> Result<(), String> {
    let ok = !value.is_empty()
        && value.len() <= 255
        && value != "."
        && value != ".."
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(format!("Invalid {kind}: {value:?}"))
    }
}

pub fn home_dir() -> Result<PathBuf, String> {
    dirs::home_dir().ok_or_else(|| "Could not find the home directory".to_string())
}

pub fn claude_dir() -> Result<PathBuf, String> {
    let dir = home_dir()?.join(".claude");
    Ok(dir.canonicalize().unwrap_or(dir))
}

/// Canonicalize a path that may not exist yet: canonicalize the deepest
/// existing ancestor and append the rest (which must be plain components).
pub fn canonicalize_lenient(path: &Path) -> Result<PathBuf, String> {
    if !path.is_absolute() {
        return Err(format!("Path must be absolute: {}", path.display()));
    }
    let mut existing = path.to_path_buf();
    let mut rest: Vec<std::ffi::OsString> = Vec::new();
    while !existing.exists() {
        match (existing.file_name(), existing.parent()) {
            (Some(name), Some(parent)) => {
                rest.push(name.to_os_string());
                existing = parent.to_path_buf();
            }
            _ => return Err(format!("Invalid path: {}", path.display())),
        }
    }
    let mut out = existing
        .canonicalize()
        .map_err(|e| format!("Cannot resolve {}: {e}", existing.display()))?;
    for part in rest.into_iter().rev() {
        let p = Path::new(&part);
        if p.components().any(|c| !matches!(c, Component::Normal(_))) {
            return Err(format!("Invalid path: {}", path.display()));
        }
        out.push(part);
    }
    Ok(out)
}

/// Resolve `path` and require it to be inside `root` (after following symlinks).
#[allow(dead_code)]
pub fn resolve_within(root: &Path, path: &Path) -> Result<PathBuf, String> {
    let root = root
        .canonicalize()
        .map_err(|e| format!("Cannot resolve {}: {e}", root.display()))?;
    let full = if path.is_absolute() {
        path.to_path_buf()
    } else {
        root.join(path)
    };
    let resolved = canonicalize_lenient(&full)?;
    if resolved.starts_with(&root) {
        Ok(resolved)
    } else {
        Err(format!(
            "Access denied: {} is outside {}",
            resolved.display(),
            root.display()
        ))
    }
}

// ---------------------------------------------------------------------------
// Approved project folders
// ---------------------------------------------------------------------------

static APPROVED: Mutex<Option<HashSet<PathBuf>>> = Mutex::new(None);
/// Home folder approval lasts only for this app run.
static HOME_APPROVED_THIS_RUN: Mutex<bool> = Mutex::new(false);

static APPROVED_FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Call once at startup so approvals can be checked without an AppHandle.
pub fn init<R: Runtime>(app: &AppHandle<R>) -> Result<(), String> {
    let dir = app
        .path()
        .app_data_dir()
        .map_err(|e| format!("No app data directory: {e}"))?;
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let _ = APPROVED_FILE.set(dir.join("approved_projects.json"));
    Ok(())
}

fn approved_file() -> Result<PathBuf, String> {
    APPROVED_FILE
        .get()
        .cloned()
        .ok_or_else(|| "security::init was not called".to_string())
}

fn load_approved() -> HashSet<PathBuf> {
    let mut set = HashSet::new();
    if let Ok(file) = approved_file() {
        if let Ok(text) = fs::read_to_string(file) {
            if let Ok(list) = serde_json::from_str::<Vec<PathBuf>>(&text) {
                set.extend(list);
            }
        }
    }
    // Folders Claude Code has already been used in are trusted.
    if let Ok(projects) = crate::commands::claude::known_project_paths() {
        for p in projects {
            if let Ok(c) = PathBuf::from(p).canonicalize() {
                if forbidden_root(&c).is_none() && canonical_home().as_ref() != Some(&c) {
                    set.insert(c);
                }
            }
        }
    }
    set
}

fn save_approved(set: &HashSet<PathBuf>) -> Result<(), String> {
    let mut list: Vec<&PathBuf> = set.iter().collect();
    list.sort();
    let text = serde_json::to_string_pretty(&list).map_err(|e| e.to_string())?;
    fs::write(approved_file()?, text).map_err(|e| e.to_string())
}

fn is_approved(path: &Path) -> bool {
    if canonical_home().as_deref() == Some(path) {
        return *HOME_APPROVED_THIS_RUN.lock().unwrap_or_else(|e| e.into_inner());
    }
    let mut guard = APPROVED.lock().unwrap_or_else(|e| e.into_inner());
    let set = guard.get_or_insert_with(load_approved);
    set.contains(path)
}

/// Test helper: mark a folder as approved without a dialog.
#[cfg(test)]
pub fn approve_for_test(path: &Path) {
    let mut guard = APPROVED.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .get_or_insert_with(HashSet::new)
        .insert(path.canonicalize().unwrap());
}

/// Non-interactive check: `project_path` must already be an approved project
/// folder (used by commands that only make sense after a session ran there).
pub fn require_already_approved(project_path: &Path) -> Result<PathBuf, String> {
    let path = project_path
        .canonicalize()
        .map_err(|e| format!("Project directory not found: {} ({e})", project_path.display()))?;
    if forbidden_root(&path).is_some() {
        return Err(format!("Not allowed as a project folder: {}", path.display()));
    }
    if is_approved(&path) {
        return Ok(path);
    }
    // Claude Code may have been used there since the cache was built.
    let mut guard = APPROVED.lock().unwrap_or_else(|e| e.into_inner());
    let fresh = load_approved();
    let set = guard.get_or_insert_with(HashSet::new);
    set.extend(fresh);
    if set.contains(&path) {
        Ok(path)
    } else {
        Err(format!("Project folder has not been approved: {}", path.display()))
    }
}

fn canonical_home() -> Option<PathBuf> {
    home_dir().ok().and_then(|h| h.canonicalize().ok())
}

/// Credential and configuration folders in $HOME that opcode never touches
/// as project files (~/.claude is handled separately).
const SENSITIVE_HOME_DIRS: &[&str] = &[
    ".ssh", ".gnupg", ".config", ".local", ".mozilla", ".pki", ".aws", ".kube", ".docker",
    ".password-store", ".var",
];

fn is_sensitive(path: &Path) -> bool {
    let Some(h) = canonical_home() else { return false };
    SENSITIVE_HOME_DIRS.iter().any(|d| path.starts_with(h.join(d)))
        || path.starts_with(h.join(".claude"))
}

/// Folders that are never accepted as a project root.
fn forbidden_root(path: &Path) -> Option<&'static str> {
    if path == Path::new("/") {
        return Some("the whole filesystem");
    }
    if is_sensitive(path) {
        return Some("a configuration or credentials folder");
    }
    for sys in ["/etc", "/usr", "/boot", "/proc", "/sys", "/dev", "/bin", "/sbin", "/lib", "/lib64"] {
        if path.starts_with(sys) {
            return Some("a system folder");
        }
    }
    None
}

/// Require `project_path` to be an approved project folder. Unknown folders
/// are approved through a native dialog, and the answer is remembered.
pub async fn approved_project<R: Runtime>(
    app: &AppHandle<R>,
    project_path: &str,
) -> Result<PathBuf, String> {
    let path = PathBuf::from(project_path)
        .canonicalize()
        .map_err(|e| format!("Project directory not found: {project_path} ({e})"))?;
    if !path.is_dir() {
        return Err(format!("Not a directory: {}", path.display()));
    }
    if let Some(why) = forbidden_root(&path) {
        return Err(format!(
            "opcode will not use {} as a project folder ({why}).",
            path.display()
        ));
    }
    if canonical_home().as_deref() == Some(path.as_path()) {
        // The home folder is allowed, but never remembered across runs.
        if *HOME_APPROVED_THIS_RUN.lock().unwrap_or_else(|e| e.into_inner()) {
            return Ok(path);
        }
        require_confirm(
            app,
            "Use your whole home folder as a project?",
            &format!(
                "opcode wants to work in your home folder:\n\n{}\n\nClaude sessions there can reach everything you own (credential folders like ~/.ssh stay blocked for opcode's own file features, but Claude's tools are only limited by its permission mode). This approval lasts until opcode is closed.",
                path.display()
            ),
            "Allow for this run",
        )
        .await?;
        *HOME_APPROVED_THIS_RUN.lock().unwrap_or_else(|e| e.into_inner()) = true;
        return Ok(path);
    }
    if is_approved(&path) {
        return Ok(path);
    }
    // Re-scan in case Claude Code was used there since the cache was built.
    {
        let mut guard = APPROVED.lock().unwrap_or_else(|e| e.into_inner());
        let fresh = load_approved();
        let set = guard.get_or_insert_with(HashSet::new);
        set.extend(fresh);
        if set.contains(&path) {
            return Ok(path);
        }
    }
    require_confirm(
        app,
        "Allow this project folder?",
        &format!(
            "opcode wants to work in:\n\n{}\n\nClaude sessions, file browsing and CLAUDE.md edits will be allowed inside this folder. Only allow folders you opened yourself.",
            path.display()
        ),
        "Allow folder",
    )
    .await?;
    let mut guard = APPROVED.lock().unwrap_or_else(|e| e.into_inner());
    let set = guard.get_or_insert_with(load_approved);
    set.insert(path.clone());
    save_approved(set)?;
    Ok(path)
}

/// Resolve a file path that must be inside `~/.claude` or an approved project.
pub async fn allowed_file<R: Runtime>(_app: &AppHandle<R>, file_path: &str) -> Result<PathBuf, String> {
    let resolved = canonicalize_lenient(Path::new(file_path))?;
    let claude = claude_dir()?;
    if resolved.starts_with(&claude) {
        return Ok(resolved);
    }
    if is_sensitive(&resolved) {
        return Err(format!("Access denied: {} is in a protected folder.", resolved.display()));
    }
    let home_ok = *HOME_APPROVED_THIS_RUN.lock().unwrap_or_else(|e| e.into_inner());
    if home_ok && canonical_home().is_some_and(|h| resolved.starts_with(h)) {
        return Ok(resolved);
    }
    // Find the approved project that contains it.
    let approved: Vec<PathBuf> = {
        let mut guard = APPROVED.lock().unwrap_or_else(|e| e.into_inner());
        guard.get_or_insert_with(load_approved).iter().cloned().collect()
    };
    if approved.iter().any(|root| resolved.starts_with(root)) {
        return Ok(resolved);
    }
    Err(format!(
        "Access denied: {} is not inside ~/.claude or an approved project folder.",
        resolved.display()
    ))
}

/// Only `CLAUDE.md` files (any case) may be read or written by the CLAUDE.md editor.
pub fn require_claude_md(path: &Path) -> Result<(), String> {
    match path.file_name().and_then(|n| n.to_str()) {
        Some(name) if name.eq_ignore_ascii_case("CLAUDE.md") => Ok(()),
        _ => Err(format!("Only CLAUDE.md files can be opened here: {}", path.display())),
    }
}

/// Mask secrets in text written to logs.
pub fn redact(text: &str) -> String {
    use std::sync::OnceLock;
    static RE: OnceLock<regex::Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        regex::Regex::new(
            r"(?ix)
            (sk-ant-[a-z0-9_\-]+)
            | (gh[pousr]_[a-z0-9]{20,})
            | (://[^/\s:@]+:)[^@\s]+@
            | ((?:key|token|secret|password|passwd|auth)[a-z_]*\s*[=:]\s*)[^\s,;&]+
            | ([a-z0-9_\-]{32,})",
        )
        .expect("valid redaction regex")
    });
    re.replace_all(text, |c: &regex::Captures| {
        if let Some(m) = c.get(3) {
            format!("{}***@", m.as_str())
        } else if let Some(m) = c.get(4) {
            format!("{}***", m.as_str())
        } else {
            "***".to_string()
        }
    })
    .into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids() {
        assert!(validate_id("id", "abc-123_x.jsonl").is_ok());
        for bad in ["", ".", "..", "a/b", "../x", "a\\b", "a b", "a\nb"] {
            assert!(validate_id("id", bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn within() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        fs::create_dir_all(root.join("sub")).unwrap();
        assert!(resolve_within(root, Path::new("sub/new.md")).is_ok());
        assert!(resolve_within(root, Path::new("../escape")).is_err());
        assert!(resolve_within(root, &root.join("sub/../../escape")).is_err());
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("/etc", root.join("link")).unwrap();
            assert!(resolve_within(root, Path::new("link/passwd")).is_err());
        }
    }

    #[test]
    fn redaction() {
        let r = redact("ANTHROPIC_API_KEY=sk-ant-api03-abc_DEF-123 http://user:pw@proxy:8080 token: xyz");
        assert!(!r.contains("sk-ant-api03"), "{r}");
        assert!(!r.contains("pw@"), "{r}");
        assert!(!r.contains("xyz"), "{r}");
    }
}
