//! Claude Code hook entry points (`rigsem hook ...`). Read hook JSON on stdin, write hook JSON on
//! stdout, and NEVER block a tool call because of an internal error: on any failure print nothing
//! and exit 0 (fail open). OWNER: CLI agent. See docs/DESIGN.md "Claude Code hook".

use crate::config::Config;

/// PreToolUse for Bash and PowerShell. Returns the JSON to print, or None for "no opinion".
pub fn pre_tool_use(_input_json: &str, _cfg: &Config) -> Option<String> {
    todo!("cli: hook::pre_tool_use")
}

/// SessionStart / SubagentStart: a one-line state summary as additionalContext, or None.
pub fn session_context(_input_json: &str, _cfg: &Config) -> Option<String> {
    todo!("cli: hook::session_context")
}

/// Does this shell command contain a heavy simple command per the configured patterns?
pub fn is_heavy(_command: &str, _cfg: &Config) -> bool {
    todo!("cli: hook::is_heavy")
}

/// Rewrite a Bash command so it runs inside `rigsem run`.
pub fn wrap_bash(_command: &str, _kind: &str, _session: Option<&str>) -> String {
    todo!("cli: hook::wrap_bash")
}

/// Rewrite a PowerShell command so it runs inside `rigsem run`.
pub fn wrap_powershell(_command: &str, _kind: &str, _session: Option<&str>) -> String {
    todo!("cli: hook::wrap_powershell")
}
