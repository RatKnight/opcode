//! KDE notifications when a chat needs the user (RatKnight fork).
//!
//! Sent from Rust with the system's `notify-send`, only while the opcode
//! window is not focused. Nothing here is callable from the page.

use tauri::{AppHandle, Manager};

/// Notification bodies are parsed as markup, so strip what could form tags.
fn plain(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() && !matches!(c, '<' | '>' | '&'))
        .take(60)
        .collect()
}

/// A chat run ended: finished, blocked waiting for approval, or failed.
pub fn chat_finished(app: &AppHandle, project_path: &str, success: bool, blocked: bool) {
    let focused = app
        .get_webview_window("main")
        .and_then(|w| w.is_focused().ok())
        .unwrap_or(false);
    if focused {
        return;
    }
    let project = std::path::Path::new(project_path)
        .file_name()
        .map(|n| plain(&n.to_string_lossy()))
        .unwrap_or_default();
    let (title, body) = if blocked {
        (
            "Claude needs your approval",
            "Open opcode and choose Allow once, Allow for this chat, or Dismiss.",
        )
    } else if success {
        ("Claude finished", "Open opcode to see the reply.")
    } else {
        (
            "Claude stopped with an error",
            "Open opcode to read the error, then send your message again.",
        )
    };
    let body = format!("{project}: {body}");
    tokio::spawn(async move {
        let sent = tokio::process::Command::new("notify-send")
            .args(["--app-name=opcode", "--icon=opcode-rat", "--", title, &body])
            .status()
            .await;
        if let Err(e) = sent {
            log::warn!("Could not send a notification: {e}");
        }
    });
}

#[cfg(test)]
mod tests {
    #[test]
    fn strips_markup() {
        assert_eq!(super::plain("<a href=x>&\n"), "a href=x");
    }
}
