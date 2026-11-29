//! Per-chat permission state (RatKnight fork).
//!
//! Default for every chat ("standard"):
//! - `--permission-mode acceptEdits`: file edits inside the project go through;
//! - anything else not allowed by ~/.claude/settings.json is denied;
//! - when Claude is denied, Rust records exactly what was blocked. The user
//!   approves it through a native dialog (once, or for the rest of the chat),
//!   and the approved rules are passed as `--allowedTools` on the next run;
//! - an appended system prompt asks Claude to check in the chat before changes.
//!
//! "full" mode adds `--dangerously-skip-permissions`; switching it on needs a
//! native confirmation. All state lives here, not in the webview, and is
//! saved per Claude session id.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use tauri::{AppHandle, Manager};

/// Standing instruction added to every chat.
pub const ASK_BEFORE_CHANGES_PROMPT: &str = "\
You are running inside the opcode desktop app. Before taking any action that changes anything \
(editing, creating, moving or deleting files; running commands that install, modify, commit, \
push, deploy, send or delete; changing settings or services), stop and ask the user in the chat, \
describing exactly what you intend to do, and wait for their reply. Reading files, searching, and \
running read-only commands do not need permission. If the user has already given permission \
earlier in this conversation for that action or that kind of action, go ahead without asking \
again. If a tool call is denied by the app's permission system, tell the user what you tried to \
run; they can approve it with the buttons in the app. If you are unsure whether something counts \
as a change, ask.";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ChatPermissions {
    /// "standard" or "full"
    pub mode: String,
    /// `--allowedTools` rules approved for the rest of this chat.
    pub allowed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Denial {
    pub tool_name: String,
    pub rule: String,
    pub summary: String,
}

#[derive(Default)]
struct State {
    loaded: bool,
    chats: HashMap<String, ChatPermissions>,
    /// Rules approved "once": used by the next run of that chat, then dropped.
    once: HashMap<String, Vec<String>>,
    /// Latest denials seen in each chat's output.
    denials: HashMap<String, Vec<Denial>>,
    /// Full access approved for the next *new* chat in a project folder.
    pending_new_full: HashMap<String, bool>,
}

static STATE: Mutex<Option<State>> = Mutex::new(None);
static FILE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn init(app: &AppHandle) {
    if let Ok(dir) = app.path().app_data_dir() {
        let _ = fs::create_dir_all(&dir);
        let _ = FILE.set(dir.join("chat_permissions.json"));
    }
}

fn with_state<T>(f: impl FnOnce(&mut State) -> T) -> T {
    let mut guard = STATE.lock().unwrap_or_else(|e| e.into_inner());
    let state = guard.get_or_insert_with(State::default);
    if !state.loaded {
        state.loaded = true;
        if let Some(file) = FILE.get() {
            if let Ok(text) = fs::read_to_string(file) {
                if let Ok(chats) = serde_json::from_str(&text) {
                    state.chats = chats;
                }
            }
        }
    }
    f(state)
}

fn save(state: &State) {
    if let Some(file) = FILE.get() {
        if let Ok(text) = serde_json::to_string_pretty(&state.chats) {
            let _ = fs::write(file, text);
        }
    }
}

fn key_ok(session_id: &str) -> Result<(), String> {
    crate::security::validate_id("session id", session_id)
}

/// What a run of this chat will be allowed to do. Called while building args.
#[derive(Debug, Clone)]
pub struct RunPermissions {
    /// Session id this run resumes (None for a new chat).
    pub session_key: Option<String>,
    #[allow(dead_code)]
    pub project_path: String,
    pub full: bool,
    pub allowed: Vec<String>,
}

pub fn for_run(session_key: Option<&str>, project_path: &str) -> RunPermissions {
    with_state(|s| {
        let (full, mut allowed) = match session_key {
            Some(k) => {
                let chat = s.chats.get(k).cloned().unwrap_or_default();
                (chat.mode == "full", chat.allowed)
            }
            None => (
                s.pending_new_full.remove(project_path).unwrap_or(false),
                Vec::new(),
            ),
        };
        if let Some(k) = session_key {
            if let Some(once) = s.once.remove(k) {
                allowed.extend(once);
            }
        }
        allowed.sort();
        allowed.dedup();
        RunPermissions {
            session_key: session_key.map(str::to_string),
            project_path: project_path.to_string(),
            full,
            allowed,
        }
    })
}

/// Append permission arguments for a chat run.
pub fn apply_args(mut args: Vec<String>, run: &RunPermissions) -> Vec<String> {
    args.push("--append-system-prompt".to_string());
    args.push(ASK_BEFORE_CHANGES_PROMPT.to_string());
    if run.full {
        log::info!("Chat run with full access (--dangerously-skip-permissions)");
        args.push("--dangerously-skip-permissions".to_string());
    } else {
        args.push("--permission-mode".to_string());
        args.push("acceptEdits".to_string());
        if !run.allowed.is_empty() {
            // Variadic flag: keep it last so nothing after it is swallowed.
            args.push("--allowedTools".to_string());
            args.extend(run.allowed.iter().cloned());
        }
    }
    args
}

fn rule_for(tool_name: &str, input: &serde_json::Value) -> (String, String) {
    let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    match tool_name {
        "Bash" => {
            let cmd = s("command");
            let one_line: String = cmd.replace(['\n', '\r'], " ");
            (format!("Bash({one_line})"), format!("Run: {cmd}"))
        }
        "WebFetch" => {
            let url = s("url");
            let host = url
                .split("://")
                .nth(1)
                .and_then(|r| r.split(['/', '?', '#']).next())
                .unwrap_or("")
                .to_string();
            if host.is_empty() {
                ("WebFetch".to_string(), "Fetch web pages".to_string())
            } else {
                (format!("WebFetch(domain:{host})"), format!("Fetch from {host}: {url}"))
            }
        }
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let path = s("file_path");
            (
                tool_name.to_string(),
                format!("{tool_name} {path} (approves {tool_name} for any file)"),
            )
        }
        other => (other.to_string(), format!("Use the {other} tool")),
    }
}

/// Watch a chat's stream-json output: bind the session id Claude reports to
/// this run's permissions, and record permission denials.
pub fn observe(run: &RunPermissions, msg: &serde_json::Value) {
    let Some(sid) = msg.get("session_id").and_then(|v| v.as_str()) else {
        return;
    };
    if key_ok(sid).is_err() {
        return;
    }
    let is_init = msg["type"] == "system" && msg["subtype"] == "init";
    let is_result = msg["type"] == "result";
    if !is_init && !is_result {
        return;
    }
    with_state(|s| {
        if is_init {
            // Carry this chat's mode and approvals over to the id Claude uses.
            let mut chat = run
                .session_key
                .as_ref()
                .and_then(|k| s.chats.get(k).cloned())
                .unwrap_or_default();
            if run.full {
                chat.mode = "full".to_string();
            }
            if chat.mode.is_empty() {
                chat.mode = "standard".to_string();
            }
            let changed = s.chats.get(sid).map(|c| (c.mode.clone(), c.allowed.clone()))
                != Some((chat.mode.clone(), chat.allowed.clone()));
            s.chats.insert(sid.to_string(), chat);
            if changed {
                save(s);
            }
        }
        if is_result {
            let list: Vec<Denial> = msg
                .get("permission_denials")
                .and_then(|v| v.as_array())
                .map(|a| {
                    a.iter()
                        .filter_map(|d| {
                            let tool = d.get("tool_name")?.as_str()?;
                            let input = d.get("tool_input").cloned().unwrap_or_default();
                            let (rule, summary) = rule_for(tool, &input);
                            Some(Denial { tool_name: tool.to_string(), rule, summary })
                        })
                        .collect()
                })
                .unwrap_or_default();
            if list.is_empty() {
                s.denials.remove(sid);
            } else {
                s.denials.insert(sid.to_string(), list);
            }
        }
    });
}

#[derive(Debug, Serialize)]
pub struct ChatPermissionInfo {
    pub mode: String,
    pub allowed: Vec<String>,
    pub denials: Vec<Denial>,
}

/// Current permission mode, approvals and pending denials for a chat.
#[tauri::command]
pub async fn get_chat_permissions(session_id: Option<String>) -> Result<ChatPermissionInfo, String> {
    let Some(sid) = session_id else {
        return Ok(ChatPermissionInfo { mode: "standard".into(), allowed: vec![], denials: vec![] });
    };
    key_ok(&sid)?;
    Ok(with_state(|s| {
        let chat = s.chats.get(&sid).cloned().unwrap_or_default();
        ChatPermissionInfo {
            mode: if chat.mode.is_empty() { "standard".into() } else { chat.mode },
            allowed: chat.allowed,
            denials: s.denials.get(&sid).cloned().unwrap_or_default(),
        }
    }))
}

/// Turn full access on (native confirmation) or off for a chat. With no
/// session id yet, it applies to the next new chat started in `project_path`.
#[tauri::command]
pub async fn set_chat_full_access(
    app: AppHandle,
    session_id: Option<String>,
    project_path: String,
    enabled: bool,
) -> Result<String, String> {
    if let Some(sid) = &session_id {
        key_ok(sid)?;
    }
    if enabled {
        crate::security::require_confirm(
            &app,
            "Give Claude full access in this chat?",
            "Claude will be able to run any command and edit or delete any file without being blocked. \
It is still told to ask you in the chat before changing things, but that is an instruction, not a block. \
Your permission rules in ~/.claude/settings.json are skipped while this is on.",
            "Give full access",
        )
        .await?;
    }
    let mode = if enabled { "full" } else { "standard" };
    with_state(|s| match &session_id {
        Some(sid) => {
            s.chats.entry(sid.clone()).or_default().mode = mode.to_string();
            save(s);
        }
        None => {
            if enabled {
                s.pending_new_full.insert(project_path.clone(), true);
            } else {
                s.pending_new_full.remove(&project_path);
            }
        }
    });
    Ok(mode.to_string())
}

/// Show the tool calls Claude was just denied in a native dialog and, if the
/// user approves, allow them once or for the rest of the chat. Returns the
/// approved summaries so the UI can tell Claude to continue.
#[tauri::command]
pub async fn approve_denied_tools(
    app: AppHandle,
    session_id: String,
    scope: String,
) -> Result<Vec<String>, String> {
    key_ok(&session_id)?;
    let for_chat = match scope.as_str() {
        "once" => false,
        "chat" => true,
        _ => return Err("scope must be 'once' or 'chat'".to_string()),
    };
    let denials = with_state(|s| s.denials.get(&session_id).cloned().unwrap_or_default());
    if denials.is_empty() {
        return Err("Nothing is waiting for approval in this chat.".to_string());
    }
    let list = denials
        .iter()
        .map(|d| format!("• {}", d.summary))
        .collect::<Vec<_>>()
        .join("\n");
    crate::security::require_confirm(
        &app,
        if for_chat { "Allow for the rest of this chat?" } else { "Allow once?" },
        &format!(
            "Claude was blocked from:\n\n{}\n\n{}",
            list,
            if for_chat {
                "These will be allowed for every later message in this chat."
            } else {
                "These will be allowed for the next message only."
            }
        ),
        if for_chat { "Allow for this chat" } else { "Allow once" },
    )
    .await?;
    let rules: Vec<String> = denials.iter().map(|d| d.rule.clone()).collect();
    with_state(|s| {
        if for_chat {
            let chat = s.chats.entry(session_id.clone()).or_default();
            if chat.mode.is_empty() {
                chat.mode = "standard".into();
            }
            chat.allowed.extend(rules);
            chat.allowed.sort();
            chat.allowed.dedup();
            save(s);
        } else {
            s.once.entry(session_id.clone()).or_default().extend(rules);
        }
        s.denials.remove(&session_id);
    });
    Ok(denials.into_iter().map(|d| d.summary).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn rules() {
        assert_eq!(rule_for("Bash", &json!({"command": "git status"})).0, "Bash(git status)");
        assert_eq!(
            rule_for("WebFetch", &json!({"url": "https://docs.rs/x?y"})).0,
            "WebFetch(domain:docs.rs)"
        );
        assert_eq!(rule_for("mcp__x__y", &json!({})).0, "mcp__x__y");
    }

    #[test]
    fn args_standard_vs_full() {
        let mut run = RunPermissions {
            session_key: None,
            project_path: "/p".into(),
            full: false,
            allowed: vec!["Bash(ls)".into()],
        };
        let a = apply_args(vec![], &run);
        assert!(a.contains(&"acceptEdits".to_string()));
        assert_eq!(a.last().unwrap(), "Bash(ls)");
        assert!(!a.iter().any(|x| x == "--dangerously-skip-permissions"));
        run.full = true;
        let a = apply_args(vec![], &run);
        assert!(a.iter().any(|x| x == "--dangerously-skip-permissions"));
        assert!(!a.iter().any(|x| x == "--allowedTools"));
    }
}
