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
        if !event.is_object() {
            continue;
        }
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
