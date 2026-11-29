//! In-app update button (RatKnight fork).
//!
//! The app does not update itself. Updates are built and installed by
//! `opcode-update.sh` (packaging/linux), run hourly by the user systemd unit
//! `opcode-update.service`. These commands only:
//!   - report which commit is running / installed / newest on the fork's
//!     `rat` branch, and what changed in between;
//!   - start that same systemd unit early;
//!   - restart the app so a freshly installed build is used.
//! Nothing here takes a command, path or URL from the page.

use std::path::PathBuf;
use std::time::Duration;

use serde::Serialize;
use tauri::AppHandle;
use tokio::process::Command;

const UNIT: &str = "opcode-update.service";
const BRANCH_REF: &str = "origin/rat";
/// Set by opcode-update.sh at build time (`OPCODE_COMMIT=<sha> cargo build`).
const RUNNING_COMMIT: Option<&str> = option_env!("OPCODE_COMMIT");

#[derive(Serialize)]
pub struct UpdateStatus {
    /// Commit this binary was built from (None for dev builds).
    pub running: Option<String>,
    /// Commit the updater last installed.
    pub installed: Option<String>,
    /// Newest commit on the fork's `rat` branch (None if never fetched).
    pub latest: Option<String>,
    /// One line per commit between installed and latest, newest first.
    pub changes: Vec<String>,
    /// The update service is building right now.
    pub updating: bool,
    /// The last update run failed (details in the log).
    pub last_run_failed: bool,
    /// Checking the fork failed (offline etc.); `latest` may be stale.
    pub fetch_error: Option<String>,
    pub log_path: String,
}

fn state_dir() -> Result<PathBuf, String> {
    let data = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| dirs::home_dir().map(|h| h.join(".local/share")))
        .ok_or("Could not find the home directory")?;
    Ok(data.join("opcode-rat"))
}

fn is_sha(s: &str) -> bool {
    s.len() == 40 && s.chars().all(|c| c.is_ascii_hexdigit())
}

async fn run(cmd: &mut Command, secs: u64) -> Result<String, String> {
    cmd.kill_on_drop(true)
        .env("GIT_TERMINAL_PROMPT", "0")
        .stdin(std::process::Stdio::null());
    let out = tokio::time::timeout(Duration::from_secs(secs), cmd.output())
        .await
        .map_err(|_| "timed out".to_string())?
        .map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr);
        Err(err.lines().last().unwrap_or("failed").chars().take(200).collect())
    }
}

async fn unit_property(prop: &str) -> String {
    run(
        Command::new("systemctl").args(["--user", "show", "--value", "-p", prop, UNIT]),
        10,
    )
    .await
    .unwrap_or_default()
}

/// Report update state. With `fetch`, first ask GitHub for the newest commit
/// on `rat` (git fetch into the updater's own clone).
#[tauri::command]
pub async fn get_update_status(fetch: bool) -> Result<UpdateStatus, String> {
    let dir = state_dir()?;
    let src = dir.join("src");
    let installed = std::fs::read_to_string(dir.join("installed-commit"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| is_sha(s));

    let active = unit_property("ActiveState").await;
    let updating = active == "activating" || active == "active";
    let last_run_failed = !updating && {
        let result = unit_property("Result").await;
        !result.is_empty() && result != "success"
    };

    let have_clone = src.join(".git").is_dir();
    let mut fetch_error = None;
    if fetch && !updating {
        if !have_clone {
            fetch_error = Some("The updater has not run yet.".into());
        } else if let Err(e) = run(
            Command::new("git").arg("-C").arg(&src).args(["fetch", "--quiet", "origin", "rat"]),
            30,
        )
        .await
        {
            fetch_error = Some(format!("Couldn't reach GitHub: {e}"));
        }
    }

    let latest = if have_clone {
        run(Command::new("git").arg("-C").arg(&src).args(["rev-parse", BRANCH_REF]), 10)
            .await
            .ok()
            .filter(|s| is_sha(s))
    } else {
        None
    };

    let mut changes = Vec::new();
    if let (Some(latest), true) = (&latest, have_clone) {
        let range = match &installed {
            Some(i) if i != latest => format!("{i}..{latest}"),
            Some(_) => String::new(),
            None => format!("{latest}~1..{latest}"),
        };
        if !range.is_empty() {
            if let Ok(log) = run(
                Command::new("git")
                    .arg("-C")
                    .arg(&src)
                    .args(["log", "--max-count=20", "--format=%h %s", &range, "--"]),
                10,
            )
            .await
            {
                changes = log.lines().map(|l| l.chars().take(160).collect()).collect();
            }
        }
    }

    Ok(UpdateStatus {
        running: RUNNING_COMMIT.filter(|s| is_sha(s)).map(str::to_string),
        installed,
        latest,
        changes,
        updating,
        last_run_failed,
        fetch_error,
        log_path: dir.join("update.log").display().to_string(),
    })
}

/// Start the update service now instead of waiting for the hourly timer.
/// It builds the fork's `rat` branch, runs the tests and installs if they pass.
#[tauri::command]
pub async fn start_update() -> Result<(), String> {
    // A failed earlier run is retried too: the script builds whenever the
    // installed commit differs from the newest one.
    run(
        Command::new("systemctl").args(["--user", "start", "--no-block", UNIT]),
        15,
    )
    .await
    .map(|_| ())
}

/// Restart opcode (to use a freshly installed build). Launches the
/// installed binary, not this process's own (already replaced) file.
#[tauri::command]
pub fn restart_app(app: AppHandle) -> Result<(), String> {
    let installed = dirs::home_dir()
        .ok_or("Could not find the home directory")?
        .join(".local/bin/opcode");
    let exe = if installed.is_file() {
        installed
    } else {
        std::env::current_exe().map_err(|e| e.to_string())?
    };
    std::process::Command::new(&exe)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|e| format!("Couldn't start {}: {e}", exe.display()))?;
    app.exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sha_check() {
        assert!(is_sha("3ab1012f0d5b7c1e2f3a4b5c6d7e8f9012345678"));
        assert!(!is_sha("3ab1012"));
        assert!(!is_sha("--upload-pack=x"));
    }
}
