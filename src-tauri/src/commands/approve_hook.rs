//! Exact approval of Bash commands (RatKnight fork).
//!
//! Claude Code's `--allowedTools "Bash(...)"` rules do not match compound
//! commands (pipes, `&&`, redirects), and `*` in them is a wildcard. So an
//! approved command is instead remembered as the SHA-256 of its exact text,
//! and each run gets a `PermissionRequest` hook that calls this binary:
//!
//!     opcode --approve-hook <sha256>...
//!
//! It answers "allow" only for a Bash call whose command has one of those
//! hashes, and otherwise says nothing, leaving the call blocked. The event
//! fires only when Claude Code would need permission, after any PreToolUse
//! hook has had its say, so a command another hook rewrote does not inherit
//! an approval. Deny rules still win.
//!
//! The hashes come from the chat's saved approvals; runs also carry deny
//! rules that keep Claude's tools from editing that file or opcode's programs
//! (see `permissions::protected_rules`). That limits accidents and simple
//! tampering, not a command the user approves that does so itself.

use std::io::Read;

use sha2::{Digest, Sha256};

pub const FLAG: &str = "--approve-hook";
const ALLOW: &str = r#"{"hookSpecificOutput":{"hookEventName":"PermissionRequest","decision":{"behavior":"allow"}}}"#;
const MAX_INPUT: u64 = 1024 * 1024;

pub fn hash(command: &str) -> String {
    format!("{:x}", Sha256::digest(command.as_bytes()))
}

fn decide(input: &str, approved: &[String]) -> bool {
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(input) else {
        return false;
    };
    let tool_input = &msg["tool_input"];
    if msg["hook_event_name"] != "PermissionRequest"
        || msg["tool_name"] != "Bash"
        || tool_input["dangerouslyDisableSandbox"].as_bool().unwrap_or(false)
    {
        return false;
    }
    tool_input["command"]
        .as_str()
        .is_some_and(|c| approved.contains(&hash(c)))
}

/// If started as the hook, answer and return true (the app must not start).
pub fn run_if_requested() -> bool {
    let mut args = std::env::args_os().skip(1);
    if args.next().is_none_or(|a| a != FLAG) {
        return false;
    }
    let approved: Vec<String> = args.filter_map(|a| a.into_string().ok()).collect();
    let mut input = String::new();
    if std::io::stdin().take(MAX_INPUT).read_to_string(&mut input).is_ok()
        && decide(&input, &approved)
    {
        println!("{ALLOW}");
    }
    true
}

/// The `--settings` JSON for one Claude run: deny rules, plus the hook when
/// there are approved commands. Returns None if the hook was needed but could
/// not be built safely.
pub fn settings_json(exe: Option<&str>, hashes: &[String], deny: &[String]) -> Option<String> {
    let mut settings = serde_json::json!({"permissions": {"deny": deny}});
    if !hashes.is_empty() {
        // The command is run by a shell: quote the path, and accept only hex.
        let exe = exe.filter(|e| !e.contains('\''))?;
        if !hashes.iter().all(|h| is_hash(h)) {
            return None;
        }
        let command = format!("'{exe}' {FLAG} {}", hashes.join(" "));
        settings["hooks"] = serde_json::json!({"PermissionRequest": [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": command}]}
        ]});
    }
    Some(settings.to_string())
}

pub fn is_hash(h: &str) -> bool {
    h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit())
}

/// Path of the installed program, even if an update replaced the running file.
pub fn exe_path() -> Option<String> {
    let exe = std::env::current_exe().ok()?.into_os_string().into_string().ok()?;
    Some(exe.strip_suffix(" (deleted)").map(str::to_string).unwrap_or(exe))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn allows_only_the_exact_command() {
        let approved = vec![hash("cd /x && make | tee log")];
        let call = |tool: &str, cmd: &str, extra: bool| {
            json!({"hook_event_name": "PermissionRequest", "tool_name": tool,
                   "tool_input": {"command": cmd, "dangerouslyDisableSandbox": extra}})
            .to_string()
        };
        assert!(decide(&call("Bash", "cd /x && make | tee log", false), &approved));
        for other in ["cd /x && make | tee log ", "cd /x && make", "cd /x && make | tee log; id"] {
            assert!(!decide(&call("Bash", other, false), &approved), "{other}");
        }
        assert!(!decide(&call("Write", "cd /x && make | tee log", false), &approved));
        assert!(!decide(&call("Bash", "cd /x && make | tee log", true), &approved));
        assert!(!decide("not json", &approved));
    }

    #[test]
    fn settings_refuse_unsafe_values() {
        let h = vec![hash("ls")];
        let deny = vec!["Edit(//x)".to_string()];
        let ok = settings_json(Some("/home/u/bin/opcode"), &h, &deny).unwrap();
        assert!(ok.contains("--approve-hook") && ok.contains("Edit(//x)"));
        assert!(settings_json(Some("/tmp/a'b"), &h, &deny).is_none());
        assert!(settings_json(Some("/bin/opcode"), &["x; id".to_string()], &deny).is_none());
        let plain = settings_json(None, &[], &deny).unwrap();
        assert!(plain.contains("Edit(//x)") && !plain.contains("hooks"));
    }
}
