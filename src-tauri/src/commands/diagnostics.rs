//! Local-only diagnostics log (RatKnight fork).
//!
//! Upstream sent usage events to PostHog. This fork keeps them on disk instead,
//! as JSON Lines under `<app log dir>/diagnostics/events.jsonl`, so they can be
//! used to debug problems without anything leaving the machine.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

use serde_json::Value;
use tauri::{AppHandle, Manager};

/// Rotate when the active file passes this size.
const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;
/// Rotated files kept: events.jsonl.1 .. events.jsonl.N
const KEEP_ROTATED: u32 = 3;
/// Upper bounds on what one call may write, so a misbehaving page can't fill the disk.
const MAX_EVENTS_PER_CALL: usize = 500;
const MAX_EVENT_BYTES: usize = 16 * 1024;

static WRITE_LOCK: Mutex<()> = Mutex::new(());

/// Property names whose values are content, not diagnostics. Only their
/// length is kept.
const CONTENT_KEYS: &[&str] = &[
    "prompt", "content", "message", "error", "detail", "output", "command", "query", "text",
    "stack", "trace", "input", "result", "body", "path", "file", "url", "name", "description",
];
const MAX_STRING: usize = 200;
const MAX_PROPERTIES: usize = 40;

fn plain_key(k: &str) -> bool {
    !k.is_empty() && k.len() <= 64 && k.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '$')
}

fn clean_scalar(v: &Value) -> Option<Value> {
    match v {
        Value::Bool(_) | Value::Number(_) | Value::Null => Some(v.clone()),
        Value::String(s) => {
            let short: String = s.chars().take(MAX_STRING).collect();
            Some(Value::String(crate::security::redact(&short)))
        }
        _ => None,
    }
}

/// RatKnight fork: enforce the log schema here rather than trusting the page.
/// Keeps event name, timestamp, ids and flat properties; content-like fields
/// become `<key>_len`, nested values are dropped (short string arrays kept).
fn sanitize_event(event: &Value) -> Option<Value> {
    let obj = event.as_object()?;
    let name = obj.get("event")?.as_str()?;
    if !plain_key(name) {
        return None;
    }
    let mut out = serde_json::Map::new();
    out.insert("event".into(), Value::String(name.to_string()));
    for k in ["timestamp"] {
        if let Some(n) = obj.get(k).filter(|v| v.is_number()) {
            out.insert(k.into(), n.clone());
        }
    }
    for k in ["sessionId", "userId"] {
        if let Some(Value::String(v)) = obj.get(k) {
            if v.len() <= 64 && v.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
                out.insert(k.into(), Value::String(v.clone()));
            }
        }
    }
    let mut props = serde_json::Map::new();
    if let Some(Value::Object(p)) = obj.get("properties") {
        for (k, v) in p.iter().take(MAX_PROPERTIES) {
            if !plain_key(k) {
                continue;
            }
            // Match camelCase and snake_case alike (errorMessage, error_message).
            let lower = k.to_ascii_lowercase().replace('_', "");
            let safe = matches!(k.as_str(), "tool_name" | "tools_used" | "model" | "screen_name" | "error_type" | "error_code");
            if !safe && CONTENT_KEYS.iter().any(|c| lower.contains(&c.replace('_', ""))) {
                if let Value::String(s) = v {
                    props.insert(format!("{k}_len"), Value::from(s.chars().count()));
                }
                continue;
            }
            match v {
                Value::Array(items) => {
                    let cleaned: Vec<Value> = items
                        .iter()
                        .take(50)
                        .filter(|i| i.is_string() || i.is_number() || i.is_boolean())
                        .filter_map(clean_scalar)
                        .collect();
                    props.insert(k.clone(), Value::Array(cleaned));
                }
                other => {
                    if let Some(c) = clean_scalar(other) {
                        props.insert(k.clone(), c);
                    }
                }
            }
        }
    }
    out.insert("properties".into(), Value::Object(props));
    Some(Value::Object(out))
}

fn diagnostics_dir(app: &AppHandle) -> Result<PathBuf, String> {
    let dir = app
        .path()
        .app_log_dir()
        .map_err(|e| format!("No app log directory: {e}"))?
        .join("diagnostics");
    fs::create_dir_all(&dir).map_err(|e| format!("Cannot create {}: {e}", dir.display()))?;
    Ok(dir)
}

fn rotate_if_needed(file: &PathBuf) -> std::io::Result<()> {
    let Ok(meta) = fs::metadata(file) else {
        return Ok(());
    };
    if meta.len() < MAX_FILE_BYTES {
        return Ok(());
    }
    let rotated = |n: u32| PathBuf::from(format!("{}.{n}", file.display()));
    let _ = fs::remove_file(rotated(KEEP_ROTATED));
    for n in (1..KEEP_ROTATED).rev() {
        let from = rotated(n);
        if from.exists() {
            fs::rename(&from, rotated(n + 1))?;
        }
    }
    fs::rename(file, rotated(1))
}

/// Append a batch of diagnostic events from the frontend.
#[tauri::command]
pub async fn write_diagnostic_events(app: AppHandle, events: Vec<Value>) -> Result<usize, String> {
    if events.is_empty() {
        return Ok(0);
    }
    let dir = diagnostics_dir(&app)?;
    let file = dir.join("events.jsonl");

    let _guard = WRITE_LOCK.lock().map_err(|_| "diagnostics lock poisoned")?;
    rotate_if_needed(&file).map_err(|e| format!("Log rotation failed: {e}"))?;

    let mut out = OpenOptions::new()
        .create(true)
        .append(true)
        .open(&file)
        .map_err(|e| format!("Cannot open {}: {e}", file.display()))?;

    let mut written = 0;
    for event in events.into_iter().take(MAX_EVENTS_PER_CALL) {
        let Some(event) = sanitize_event(&event) else {
            continue;
        };
        let line = serde_json::to_string(&event).map_err(|e| e.to_string())?;
        if line.len() > MAX_EVENT_BYTES {
            continue;
        }
        writeln!(out, "{line}").map_err(|e| format!("Write failed: {e}"))?;
        written += 1;
    }
    Ok(written)
}

/// Delete the diagnostics log and its rotated copies.
#[tauri::command]
pub async fn clear_diagnostic_events(app: AppHandle) -> Result<(), String> {
    let dir = diagnostics_dir(&app)?;
    let _guard = WRITE_LOCK.lock().map_err(|_| "diagnostics lock poisoned")?;
    for entry in fs::read_dir(&dir).map_err(|e| e.to_string())?.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with("events.jsonl") {
            fs::remove_file(entry.path()).map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

/// Path of the active diagnostics log, for showing in Settings.
#[tauri::command]
pub async fn get_diagnostics_log_path(app: AppHandle) -> Result<String, String> {
    Ok(diagnostics_dir(&app)?.join("events.jsonl").display().to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn drops_content_and_nesting() {
        let e = json!({
            "event": "error_occurred",
            "timestamp": 1,
            "sessionId": "abc-1",
            "properties": {
                "error_message": "cat ~/.ssh/id_ed25519: secret",
                "tool_name": "Bash",
                "nested": {"a": 1},
                "tools_used": ["Read", "Bash"],
                "api_key_hint": "sk-ant-api03-xyz_abc-123"
            }
        });
        let out = sanitize_event(&e).unwrap();
        let p = &out["properties"];
        assert!(p.get("error_message").is_none());
        assert_eq!(p["error_message_len"], 29);
        assert_eq!(p["tool_name"], "Bash");
        assert!(p.get("nested").is_none());
        assert_eq!(p["tools_used"], json!(["Read", "Bash"]));
        assert!(!p["api_key_hint"].as_str().unwrap().contains("sk-ant"));
        assert!(sanitize_event(&json!({"event": "../x"})).is_none());
    }
}
