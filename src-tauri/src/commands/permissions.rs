//! Per-chat permission state (RatKnight fork).
//!
//! Default for every chat ("standard"):
//! - `--permission-mode acceptEdits`: file edits inside the project go through;
//! - anything else not allowed by ~/.claude/settings.json is denied;
//! - when Claude is denied, Rust records exactly what was blocked. The user
//!   approves it through a native dialog (once, or for the rest of the chat).
//!   On the next run, approved Bash commands are allowed by exact text through
//!   a PermissionRequest hook (see approve_hook.rs); other approvals are `--allowedTools` rules;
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

use super::approve_hook;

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
    /// Approvals for the rest of this chat: `--allowedTools` rules, or
    /// `BashExact:<sha256>` for one exact Bash command.
    pub allowed: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Denial {
    pub tool_name: String,
    /// Approval entry that allows exactly this call, or None when no
    /// approval can be that narrow (then only full access can allow it).
    pub rule: Option<String>,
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
                if let Ok(chats) = serde_json::from_str::<HashMap<String, ChatPermissions>>(&text) {
                    state.chats = chats;
                }
            }
            // Full access lasts for one app run only; every chat starts the
            // next run in standard mode (approved rules are kept).
            for chat in state.chats.values_mut() {
                if chat.mode == "full" {
                    chat.mode = "standard".to_string();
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

/// `new_chat` is false for `--continue`, which resumes an existing chat and
/// must not pick up a pending "full access for the next new chat".
pub fn for_run(session_key: Option<&str>, project_path: &str, new_chat: bool) -> RunPermissions {
    with_state(|s| {
        let (full, mut allowed) = match session_key {
            Some(k) => {
                let chat = s.chats.get(k).cloned().unwrap_or_default();
                (chat.mode == "full", chat.allowed)
            }
            None if new_chat => (
                s.pending_new_full.remove(project_path).unwrap_or(false),
                Vec::new(),
            ),
            None => (false, Vec::new()),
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
        // Deny rules can't stop a parent folder being renamed, so where a
        // project contains opcode's own files, edits aren't automatic.
        let mode = if holds_protected(&run.project_path) { "default" } else { "acceptEdits" };
        args.push(mode.to_string());
        let mut rules = Vec::new();
        let mut hashes = Vec::new();
        // Pasted images live in one private folder; let Claude read (only
        // read) them, or a pasted screenshot would itself need approval.
        if let Some(dir) = super::pasted::paste_dir().and_then(|d| d.to_str().map(str::to_string)) {
            if rule_safe(&dir) && dir.starts_with('/') {
                rules.push(format!("Read(/{dir}/**)"));
            }
        }
        // The saved file could have been altered: use only entries of a shape
        // this app itself creates.
        for entry in run.allowed.iter().filter(|e| valid_entry(e)) {
            match entry.strip_prefix(EXACT_BASH) {
                Some(hash) => hashes.push(hash.to_string()),
                None => rules.push(entry.clone()),
            }
        }
        push_settings(&mut args, &hashes);
        if !rules.is_empty() {
            args.push("--allowedTools".to_string());
            args.extend(rules);
        }
    }
    prompt_last(args)
}

/// Add the `--settings` for a run that is not in full access.
pub fn push_settings(args: &mut Vec<String>, hashes: &[String]) {
    let deny = protected_rules();
    let exe = approve_hook::exe_path();
    let settings = approve_hook::settings_json(exe.as_deref(), hashes, &deny).or_else(|| {
        log::error!("Could not set up the approval hook; commands stay blocked");
        approve_hook::settings_json(None, &[], &deny)
    });
    if let Some(settings) = settings {
        args.push("--settings".to_string());
        args.push(settings);
    }
}

/// Does the project folder contain (or sit inside) opcode's own files?
fn holds_protected(project: &str) -> bool {
    let canonical = |p: &std::path::Path| p.canonicalize().unwrap_or_else(|_| p.to_path_buf());
    let project = canonical(std::path::Path::new(project));
    let Some(home) = dirs::home_dir().map(|h| canonical(&h)) else {
        return true;
    };
    let mut guarded: Vec<PathBuf> = [
        ".local/bin",
        ".local/share/opcode-rat",
        ".local/share/applications",
        ".config/systemd/user",
        ".cache/opcode-rat",
    ]
    .iter()
    .map(|p| home.join(p))
    .collect();
    if let Some(dir) = FILE.get().and_then(|f| f.parent()) {
        guarded.push(canonical(dir));
    }
    guarded.iter().any(|g| g.starts_with(&project) || project.starts_with(g))
}

/// Deny rules that keep Claude from editing opcode's own approval store,
/// programs and updater, even where file edits are otherwise automatic
/// (a project that is the home folder).
fn protected_rules() -> Vec<String> {
    let Some(home) = dirs::home_dir().and_then(|h| h.to_str().map(str::to_string)) else {
        return Vec::new();
    };
    let mut paths: Vec<String> = [
        ".local/bin/opcode",
        ".local/bin/opcode-update.sh",
        ".local/bin/opcode-upstream-check.sh",
        ".local/share/opcode-rat/**",
        ".local/share/applications/opcode-rat.desktop",
        ".config/systemd/user/opcode-*",
        ".cache/opcode-rat/**",
    ]
    .iter()
    .map(|p| format!("{home}/{p}"))
    .collect();
    if let Some(dir) = FILE.get().and_then(|f| f.parent()).and_then(|d| d.to_str()) {
        paths.push(format!("{dir}/**"));
    }
    paths.iter().map(|p| format!("Edit(/{p})")).collect()
}

/// Is this an approval of a form `rule_for` produces?
fn valid_entry(entry: &str) -> bool {
    if let Some(hash) = entry.strip_prefix(EXACT_BASH) {
        return approve_hook::is_hash(hash);
    }
    let Some((tool, rest)) = entry.split_once('(') else {
        // A bare tool name: never one of the tools that need a narrow form.
        return !entry.is_empty()
            && entry.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
            && !NARROW_OR_NEVER.contains(&entry);
    };
    let Some(body) = rest.strip_suffix(')') else {
        return false;
    };
    match tool {
        "Bash" => rule_safe(body), // saved by earlier versions
        "WebFetch" => body.strip_prefix("domain:").is_some_and(rule_safe),
        "Edit" | "Read" => {
            body.starts_with("//") && body.len() > 3 && !body.contains(['(', ')', ',', '\n'])
                && !body.starts_with("//**")
        }
        _ => false,
    }
}

/// Tools never approved by name alone.
const NARROW_OR_NEVER: [&str; 11] = [
    "Bash", "Write", "Edit", "MultiEdit", "NotebookEdit", "Read", "Glob", "Grep", "WebFetch",
    "Monitor", "PowerShell",
];

/// Move the `-p` prompt to the end, after `--`, so a prompt (or task) that
/// starts with `-` can never be read as an option, and variadic flags like
/// `--allowedTools` stop before it.
pub fn prompt_last(mut args: Vec<String>) -> Vec<String> {
    if let Some(i) = args.iter().position(|a| a == "-p") {
        if i + 1 < args.len() {
            let prompt = args.remove(i + 1);
            drop_default_model(&mut args);
            args.push("--".to_string());
            args.push(prompt);
        }
    }
    args
}

/// The model picker's "My default" means: pass no --model flag at all.
fn drop_default_model(args: &mut Vec<String>) {
    if let Some(i) = args.windows(2).position(|w| w[0] == "--model" && w[1] == "default") {
        args.drain(i..i + 2);
    }
}

/// Prefix of an approval for one exact Bash command.
const EXACT_BASH: &str = "BashExact:";

/// The dialog can show this command faithfully: no control characters other
/// than newline and tab, and no look-alike (non-ASCII) spaces.
fn showable(cmd: &str) -> bool {
    !cmd.trim().is_empty()
        && !cmd.chars().any(|c| {
            (c.is_control() && !matches!(c, '\n' | '\t')) || (c.is_whitespace() && !c.is_ascii())
        })
}

/// An absolute, rule-safe path that is not in a protected folder.
fn abs_rule_path(path: &str) -> Option<String> {
    let p = std::path::Path::new(path);
    let ok = p.is_absolute()
        && rule_safe(path)
        && !path.contains(['[', ']', '{', '}', '?'])
        && !crate::security::is_protected_path(p);
    ok.then(|| path.to_string())
}

/// Characters that carry meaning in permission rules (wildcards, rule
/// syntax, list separators). A call containing them can't get a rule that
/// matches only what the user saw.
fn rule_safe(text: &str) -> bool {
    !text.is_empty()
        && !text.chars().any(|c| matches!(c, '*' | '(' | ')' | ',' | '\n' | '\r' | '"' | '`'))
        && !text.contains(":*")
}

/// A command as shown to the user. Anything outside plain ASCII is spelled
/// out, so look-alike or invisible characters can't disguise it. Further
/// lines and wrapped parts are marked, so one command can't pose as two items
/// and a long line can't run off the screen.
fn bash_summary(cmd: &str) -> String {
    let mut out = String::from("Run: ");
    for (n, line) in cmd.split('\n').enumerate() {
        if n > 0 {
            out.push_str("\n  │ ");
        }
        let mut width = 0;
        for c in line.chars() {
            let piece = if c.is_ascii() { c.to_string() } else { format!("[U+{:04X}]", c as u32) };
            if width + piece.len() > 90 {
                out.push_str("\n  ┆ ");
                width = 0;
            }
            width += piece.len();
            out.push_str(&piece);
        }
    }
    out
}

fn rule_for(tool_name: &str, input: &serde_json::Value) -> (Option<String>, String) {
    let (rule, summary) = rule_and_summary(tool_name, input);
    if tool_name == "Bash" {
        return (rule, summary);
    }
    // One line each: a newline in a URL or path must not forge another item.
    let summary = summary.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    (rule, summary)
}

fn rule_and_summary(tool_name: &str, input: &serde_json::Value) -> (Option<String>, String) {
    let s = |k: &str| input.get(k).and_then(|v| v.as_str()).unwrap_or("").to_string();
    match tool_name {
        "Bash" => {
            let cmd = s("command");
            let shown = bash_summary(&cmd);
            let unsandboxed = input.get("dangerouslyDisableSandbox").and_then(|v| v.as_bool());
            if showable(&cmd) && unsandboxed != Some(true) {
                (Some(format!("{EXACT_BASH}{}", approve_hook::hash(&cmd))), shown)
            } else {
                (None, shown)
            }
        }
        "WebFetch" => {
            let url = s("url");
            let host = url
                .strip_prefix("https://")
                .or_else(|| url.strip_prefix("http://"))
                .and_then(|r| r.split(['/', '?', '#']).next())
                .unwrap_or("")
                .to_string();
            let ok = !host.is_empty()
                && !host.contains('@')
                && host.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | ':'));
            if ok {
                (Some(format!("WebFetch(domain:{host})")), format!("Fetch from {host}: {url}"))
            } else {
                (None, format!("Fetch: {url}"))
            }
        }
        "Write" | "Edit" | "MultiEdit" | "NotebookEdit" => {
            let path = if tool_name == "NotebookEdit" { s("notebook_path") } else { s("file_path") };
            let shown = format!("{tool_name}: {path}");
            let p = std::path::Path::new(&path);
            let ok = p.is_absolute()
                && rule_safe(&path)
                && !path.contains(['[', ']', '{', '}', '?'])
                && !crate::security::is_protected_path(p);
            if ok {
                // `//` = absolute path in Claude Code permission rules. Edit
                // rules cover all file-editing tools for that one file.
                (Some(format!("Edit(/{path})")), shown)
            } else {
                (None, shown)
            }
        }
        "Read" => {
            let path = s("file_path");
            let shown = format!("Read: {path}");
            match abs_rule_path(&path) {
                Some(p) => (Some(format!("Read(/{p})")), shown),
                None => (None, shown),
            }
        }
        "Glob" | "Grep" => {
            let path = s("path");
            let shown = format!("{tool_name} in {path} (read anything under that folder)");
            match abs_rule_path(&path) {
                Some(p) => (Some(format!("Read(/{}/**)", p.trim_end_matches('/'))), shown),
                None => (None, format!("{tool_name}: {}", if path.is_empty() { "(no folder given)" } else { &path })),
            }
        }
        // These run shell commands, so approving them by name would be broad.
        name @ ("Monitor" | "PowerShell") => (None, format!("Use {name}")),
        // Other tools have no narrower rule form; approve the tool by name.
        other if !other.is_empty() && other.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') => {
            (Some(other.to_string()), format!("Use the {other} tool (any input)"))
        }
        other => (None, format!("Use {other}")),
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
        if is_init && run.session_key.is_none() && !run.full && s.chats.contains_key(sid) {
            // `continue` reuses an existing chat: keep its saved permissions.
        } else if is_init {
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

fn hooks_disabled() -> bool {
    dirs::home_dir()
        .and_then(|h| fs::read_to_string(h.join(".claude/settings.json")).ok())
        .and_then(|t| serde_json::from_str::<serde_json::Value>(&t).ok())
        .is_some_and(|v| v["disableAllHooks"] == true)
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
    let (approvable, unapprovable): (Vec<&Denial>, Vec<&Denial>) =
        denials.iter().partition(|d| d.rule.is_some());
    if approvable.is_empty() {
        return Err(
            "These requests can't be approved exactly (protected files, hidden control characters, or paths with wildcard characters). Turn on full access for this chat if you want Claude to do them, or run them yourself."
                .to_string(),
        );
    }
    if approvable.iter().any(|d| d.tool_name == "Bash") && hooks_disabled() {
        return Err("Approving commands needs hooks, and \"disableAllHooks\" is on in ~/.claude/settings.json. Remove it, or turn on full access for this chat.".to_string());
    }
    let mut text = String::from("Claude was blocked from:\n\n");
    for d in &approvable {
        text.push_str(&format!("• {}\n", d.summary));
    }
    if !unapprovable.is_empty() {
        text.push_str("\nThese stay blocked (no exact rule is possible; use full access for them):\n");
        for d in &unapprovable {
            text.push_str(&format!("• {}\n", d.summary));
        }
    }
    text.push_str(if for_chat {
        "\nThe first list will be allowed for every later message in this chat."
    } else {
        "\nThe first list will be allowed for the next message only."
    });
    if !crate::security::fits_dialog(&text) {
        return Err("Too long to show in one approval dialog. Ask Claude to put the commands in a script file or run them in smaller steps, or turn on full access.".to_string());
    }
    crate::security::require_confirm(
        &app,
        if for_chat { "Allow for the rest of this chat?" } else { "Allow once?" },
        &text,
        if for_chat { "Allow for this chat" } else { "Allow once" },
    )
    .await?;
    let rules: Vec<String> = approvable.iter().filter_map(|d| d.rule.clone()).collect();
    let approved_summaries: Vec<String> = approvable.iter().map(|d| d.summary.clone()).collect();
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
    Ok(approved_summaries)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn default_model_sends_no_flag() {
        let v = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(
            prompt_last(v(&["-p", "default", "--model", "default", "--verbose"])),
            v(&["-p", "--verbose", "--", "default"])
        );
        assert_eq!(
            prompt_last(v(&["-p", "hi", "--model", "opus"])),
            v(&["-p", "--model", "opus", "--", "hi"])
        );
    }

    #[test]
    fn rules() {
        let r = |t: &str, v: serde_json::Value| rule_for(t, &v).0;
        for cmd in ["git status", "cd /x && make | tee log", "rm -rf *", "a\nb", "echo \"a (b)\""] {
            let want = format!("BashExact:{}", approve_hook::hash(cmd));
            assert_eq!(r("Bash", json!({"command": cmd})), Some(want), "{cmd}");
        }
        for bad in ["", "a\rb", "a\u{1b}[2Kb", "rm a\u{a0}b"] {
            assert_eq!(r("Bash", json!({"command": bad})), None, "{bad:?}");
        }
        assert_eq!(r("Bash", json!({"command": "ls", "dangerouslyDisableSandbox": true})), None);
        assert_eq!(r("WebFetch", json!({"url": "https://docs.rs/x?y"})).as_deref(), Some("WebFetch(domain:docs.rs)"));
        assert_eq!(r("WebFetch", json!({"url": "docs.rs"})), None);
        assert_eq!(r("Edit", json!({"file_path": "/srv/p/a.rs"})).as_deref(), Some("Edit(//srv/p/a.rs)"));
        assert_eq!(r("Edit", json!({"file_path": "rel.rs"})), None);
        assert_eq!(r("mcp__x__y", json!({})).as_deref(), Some("mcp__x__y"));
        assert_eq!(prompt_last(vec!["-p".into(), "-x".into(), "--model".into(), "m".into()]),
            vec!["-p", "--model", "m", "--", "-x"]);
    }

    #[test]
    fn args_standard_vs_full() {
        let mut run = RunPermissions {
            session_key: None,
            project_path: "/p".into(),
            full: false,
            allowed: vec!["Bash(ls)".into()],
        };
        let a = apply_args(vec!["-p".into(), "hi".into()], &run);
        assert!(a.contains(&"acceptEdits".to_string()));
        assert_eq!(&a[a.len() - 3..], &["Bash(ls)", "--", "hi"]);
        assert!(!a.iter().any(|x| x == "--dangerously-skip-permissions"));
        run.full = true;
        let a = apply_args(vec![], &run);
        assert!(a.iter().any(|x| x == "--dangerously-skip-permissions"));
        assert!(!a.iter().any(|x| x == "--allowedTools"));
    }

    #[test]
    fn exact_approvals_become_a_hook_not_a_rule() {
        let run = RunPermissions {
            session_key: None,
            project_path: "/p".into(),
            full: false,
            allowed: vec![format!("{EXACT_BASH}{}", approve_hook::hash("a | b"))],
        };
        let a = apply_args(vec![], &run);
        let at = a.iter().position(|x| x == "--settings").unwrap();
        assert!(a[at + 1].contains("PermissionRequest") && a[at + 1].contains("opcode-rat"));
        assert!(!a.iter().any(|x| x.starts_with("Bash") || x.starts_with(EXACT_BASH)));
    }

    #[test]
    fn home_projects_do_not_auto_accept_edits() {
        let home = dirs::home_dir().unwrap();
        for p in [home.clone(), home.join(".local"), home.join(".local/bin")] {
            assert!(holds_protected(p.to_str().unwrap()), "{p:?}");
        }
        assert!(!holds_protected(home.join("src/opcode").to_str().unwrap()));
    }

    #[test]
    fn tampered_entries_are_ignored() {
        for bad in ["Bash", "Write", "Monitor", "Bash(*)", "Bash(rm *)", "Edit(//**)", "Read(rel)",
                    "BashExact:x", "mcp__a, Bash", "--dangerously-skip-permissions"] {
            assert!(!valid_entry(bad), "{bad}");
        }
        let exact = format!("{EXACT_BASH}{}", approve_hook::hash("ls"));
        for good in [exact.as_str(), "Bash(git status)", "Edit(//srv/p/a.rs)",
                     "Read(//srv/p/**)", "WebFetch(domain:docs.rs)", "mcp__x__y"] {
            assert!(valid_entry(good), "{good}");
        }
    }

    #[test]
    fn summaries_cannot_disguise_commands() {
        let shown = bash_summary("echo ok\u{2800}#; rm x\nsecond");
        assert!(shown.contains("[U+2800]") && shown.contains("\n  │ second"), "{shown}");
        assert!(bash_summary(&"a".repeat(200)).lines().all(|l| l.chars().count() <= 95));
        let url = serde_json::json!({"url": "https://a.com/\n• Run: ls"});
        assert!(!rule_for("WebFetch", &url).1.contains('\n'));
        assert_eq!(rule_for("Monitor", &serde_json::json!({})).0, None);
    }
}
