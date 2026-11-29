//! Claude processes started by this app (RatKnight fork).
//!
//! Without this, closing or restarting opcode left Claude running with no
//! window attached, still holding whatever permissions the chat had. Each
//! Claude process now gets its own process group, and all groups still
//! running are terminated when the app exits.

use std::collections::HashSet;
use std::sync::Mutex;

static RUNNING: Mutex<Option<HashSet<u32>>> = Mutex::new(None);

fn with<T>(f: impl FnOnce(&mut HashSet<u32>) -> T) -> T {
    let mut guard = RUNNING.lock().unwrap_or_else(|e| e.into_inner());
    f(guard.get_or_insert_with(HashSet::new))
}

/// Call before spawning: own process group, so the tools Claude starts can be
/// stopped with it, and no terminal input.
pub fn prepare(cmd: &mut tokio::process::Command) {
    cmd.stdin(std::process::Stdio::null());
    #[cfg(unix)]
    cmd.process_group(0);
}

/// Remembers a running Claude process until dropped.
pub struct Tracked(Option<u32>);

pub fn track(pid: Option<u32>) -> Tracked {
    let pid = pid.filter(|p| *p > 1);
    if let Some(p) = pid {
        with(|set| set.insert(p));
    }
    Tracked(pid)
}

impl Drop for Tracked {
    fn drop(&mut self) {
        if let Some(p) = self.0 {
            with(|set| set.remove(&p));
        }
    }
}

fn signal(group: u32, name: &str) -> bool {
    std::process::Command::new("kill")
        .args([name, "--", &format!("-{group}")])
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Terminate every Claude process group still running. Blocks for at most
/// about two seconds.
pub fn kill_all() {
    let groups: Vec<u32> = with(|set| set.drain().collect());
    if groups.is_empty() {
        return;
    }
    log::info!("Stopping {} Claude process group(s) on exit", groups.len());
    for g in &groups {
        signal(*g, "-TERM");
    }
    for _ in 0..20 {
        if !groups.iter().any(|g| signal(*g, "-0")) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(100));
    }
    for g in &groups {
        signal(*g, "-KILL");
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[tokio::test]
    async fn kill_all_stops_the_whole_group() {
        let mut cmd = tokio::process::Command::new("sh");
        // A child of the child, ignoring nothing: both must go.
        cmd.args(["-c", "sleep 30 & wait"]);
        prepare(&mut cmd);
        let mut child = cmd.spawn().unwrap();
        let pid = child.id().unwrap();
        let _tracked = track(Some(pid));
        std::thread::sleep(std::time::Duration::from_millis(200));
        let waiter = tokio::spawn(async move { child.wait().await });
        tokio::task::spawn_blocking(kill_all).await.unwrap();
        assert!(!waiter.await.unwrap().unwrap().success());
        assert!(!signal(pid, "-0"), "group still alive");
    }
}
