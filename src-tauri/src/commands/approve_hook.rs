//! Exact approval of Bash commands (RatKnight fork).
//!
//! Claude Code's `--allowedTools "Bash(...)"` rules do not match compound
//! commands (pipes, `&&`, redirects), and `*` in them is a wildcard. So an
//! approved command is instead remembered as the SHA-256 of its exact text,
//! and each run gets a `PreToolUse` hook that calls this binary:
//!
//!     opcode --approve-hook <sha256>...
//!
//! It answers "allow" only for a Bash call whose command has one of those
//! hashes, and otherwise says nothing, leaving Claude Code's normal checks in
//! charge. Deny rules in settings still win. It reads only stdin and its
//! arguments: there is no approval file to tamper with.

use std::io::Read;

use sha2::{Digest, Sha256};

pub const FLAG: &str = "--approve-hook";
const ALLOW: &str = r#"{"hookSpecificOutput":{"hookEventName":"PreToolUse","permissionDecision":"allow","permissionDecisionReason":"Approved in opcode"}}"#;
const MAX_INPUT: u64 = 1024 * 1024;

pub fn hash(command: &str) -> String {
    format!("{:x}", Sha256::digest(command.as_bytes()))
}

fn decide(input: &str, approved: &[String]) -> bool {
    let Ok(msg) = serde_json::from_str::<serde_json::Value>(input) else {
        return false;
    };
    let tool_input = &msg["tool_input"];
    if msg["hook_event_name"] != "PreToolUse"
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

/// The `--settings` JSON that installs the hook for one Claude run.
pub fn settings_json(exe: &str, hashes: &[String]) -> Option<String> {
    // The command is run by a shell: quote the path, and accept only hex.
    if exe.contains('\'')
        || hashes.is_empty()
        || !hashes.iter().all(|h| h.len() == 64 && h.chars().all(|c| c.is_ascii_hexdigit()))
    {
        return None;
    }
    let command = format!("'{exe}' {FLAG} {}", hashes.join(" "));
    Some(
        serde_json::json!({"hooks": {"PreToolUse": [
            {"matcher": "Bash", "hooks": [{"type": "command", "command": command}]}
        ]}})
        .to_string(),
    )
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
            json!({"hook_event_name": "PreToolUse", "tool_name": tool,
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
        assert!(settings_json("/home/u/bin/opcode", &h).unwrap().contains("--approve-hook"));
        assert!(settings_json("/tmp/a'b", &h).is_none());
        assert!(settings_json("/bin/opcode", &["x; id".to_string()]).is_none());
    }
}
