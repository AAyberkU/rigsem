//! Claude Code hook entry points (`rigsem hook ...`). Read hook JSON on stdin, write hook JSON on
//! stdout, and NEVER block a tool call because of an internal error: on any failure print nothing
//! and exit 0 (fail open). See docs/DESIGN.md "Claude Code hook".

use crate::config::{Config, Paths};
use crate::format::gb;
use crate::ledger::{Ledger, TicketState, admission};
use crate::planner::{anchored, kind_from_shell_with, matches_heavy, simple_commands};
use crate::platform;
use crate::shell::{encode_ps, program_stem};
use regex::Regex;
use serde_json::{Value, json};

/// additionalContext of `rigsem hook context` stays below this many characters.
const MAX_CONTEXT_CHARS: usize = 299;

/// A rewritten command longer than this is not used (Windows command lines end at 32767
/// characters); the call then runs unchanged.
const MAX_REWRITE_CHARS: usize = 30_000;

/// PreToolUse for Bash and PowerShell. Returns the JSON to print, or None for "no opinion".
/// Only Windows, macOS and Linux have a working `rigsem run`; elsewhere the hook stays silent.
pub fn pre_tool_use(input_json: &str, cfg: &Config) -> Option<String> {
    if !cfg!(any(windows, target_os = "macos", target_os = "linux")) {
        return None;
    }
    // Already inside a rigsem job (e.g. Claude Code started through `rigsem run`): that job holds
    // the reservation, wrapping again would only add a second, nested run.
    if crate::nested::inside_job() {
        return None;
    }
    rewrite(input_json, cfg)
}

/// `pre_tool_use` without the platform check (unit-tested on every OS).
fn rewrite(input_json: &str, cfg: &Config) -> Option<String> {
    let input: Value = serde_json::from_str(input_json).ok()?;
    let powershell = match input.get("tool_name")?.as_str()? {
        "Bash" if cfg.hook.wrap_bash => false,
        "PowerShell" if cfg.hook.wrap_powershell => true,
        _ => return None,
    };
    let tool_input = input.get("tool_input")?.as_object()?;
    let command = tool_input.get("command")?.as_str()?;
    if command.trim().is_empty() || runs_rigsem(command) {
        return None;
    }
    // An ignore pattern that does not compile means "do not touch": fail open.
    let ignore: Vec<Regex> =
        cfg.hook.ignore_patterns.iter().map(|p| Regex::new(&format!("(?i){p}"))).collect::<Result<_, _>>().ok()?;
    if ignore.iter().any(|r| r.is_match(command)) {
        return None;
    }
    let heavy = anchored(&cfg.hook_patterns());
    if !heavy_with(command, &heavy) {
        return None;
    }
    let kind = kind_from_shell_with(command, &heavy);
    // Returning "allow" with a rewritten command skips the user's permission prompt for the whole
    // command line (e.g. `cargo build && rm -rf x`). Only bypass mode has no prompts to skip; in
    // every other mode leave the call untouched and tell the agent how to use rigsem instead.
    if input.get("permission_mode").and_then(Value::as_str) != Some("bypassPermissions") {
        return suggestion_json(&kind);
    }
    let session = input.get("session_id").and_then(Value::as_str).filter(|s| !s.is_empty());
    let wrapped = if powershell { wrap_powershell(command, &kind, session) } else { wrap_bash(command, &kind, session) };
    if wrapped.chars().count() > MAX_REWRITE_CHARS {
        return None;
    }
    let mut updated = tool_input.clone();
    updated.insert("command".to_string(), Value::String(wrapped));
    let out = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "permissionDecision": "allow",
            "updatedInput": updated,
            "additionalContext": format!(
                "rigsem: this command runs through rigsem (kind {kind}); it may wait in the queue while the PC is busy."
            ),
        }
    });
    serde_json::to_string(&out).ok()
}

/// Context-only answer for permission modes where rigsem must not auto-approve a rewrite.
fn suggestion_json(kind: &str) -> Option<String> {
    let out = json!({
        "hookSpecificOutput": {
            "hookEventName": "PreToolUse",
            "additionalContext": format!(
                "rigsem: this looks like a heavy job (kind {kind}). Run heavy jobs as `rigsem run --kind {kind} -- <command>` \
                 so they wait for free CPU, RAM and VRAM instead of overloading the PC."
            ),
        }
    });
    serde_json::to_string(&out).ok()
}

/// SessionStart / SubagentStart: a one-line state summary as additionalContext, or None.
pub fn session_context(input_json: &str, cfg: &Config) -> Option<String> {
    if !cfg.hook.session_context {
        return None;
    }
    let input: Value = serde_json::from_str(input_json).ok()?;
    let event = input.get("hook_event_name").and_then(Value::as_str).unwrap_or("SessionStart");
    let line = live_context_line(cfg).ok()?;
    Some(context_json(event, &line))
}

fn live_context_line(cfg: &Config) -> anyhow::Result<String> {
    let paths = Paths::resolve()?;
    let mut ledger = Ledger::open(&paths.db_file)?;
    // Cleaning up is a courtesy here; a failure must not hide the summary.
    let _ = ledger.cleanup_stale(&platform::is_alive);
    let tickets = ledger.tickets()?;
    let snap = platform::Probe::new(cfg)?.snapshot()?;
    let (running, waiting): (Vec<_>, Vec<_>) = tickets.into_iter().partition(|t| t.state == TicketState::Running);
    let cap = admission::capacity(&snap, &running, cfg);
    let vram_free = (!cap.vram_is_ram).then_some(cap.vram_free_now_mb);
    Ok(context_line(running.len(), waiting.len(), cap.ram_free_now_mb, vram_free))
}

/// The one-line summary: `... Now: 2 running, 1 waiting; RAM 12.3 GB free, VRAM 9.8 GB free.`
fn context_line(running: usize, waiting: usize, ram_free_mb: u64, vram_free_mb: Option<u64>) -> String {
    let load = if running + waiting == 0 { "idle".to_string() } else { format!("{running} running, {waiting} waiting") };
    let mut line = format!(
        "rigsem: heavy commands run through \"rigsem run\" (see the rigsem skill). Now: {load}; RAM {} GB free",
        gb(ram_free_mb)
    );
    if let Some(v) = vram_free_mb {
        line.push_str(&format!(", VRAM {} GB free", gb(v)));
    }
    line.push('.');
    line.chars().take(MAX_CONTEXT_CHARS).collect()
}

fn context_json(event: &str, line: &str) -> String {
    json!({ "hookSpecificOutput": { "hookEventName": event, "additionalContext": line } }).to_string()
}

/// Does this shell command contain a heavy simple command per the configured patterns?
#[allow(dead_code, reason = "public contract; `pre_tool_use` reuses its compiled patterns instead")]
pub fn is_heavy(command: &str, cfg: &Config) -> bool {
    heavy_with(command, &anchored(&cfg.hook_patterns()))
}

fn heavy_with(command: &str, heavy: &[Regex]) -> bool {
    simple_commands(command).iter().any(|w| matches_heavy(w, heavy))
}

/// Is any simple command of the line `rigsem` itself (already wrapped, or a rigsem command)?
/// A path that merely contains the word, like `cd C:\work\rigsem`, does not count.
fn runs_rigsem(command: &str) -> bool {
    simple_commands(command).iter().any(|w| w.first().is_some_and(|p| program_stem(p) == "rigsem"))
}

/// The shell word that runs the wrapped script. Git Bash sets `$BASH`. On macOS and Linux the
/// Bash tool may run zsh (`$BASH` is unset there), so the script then runs in zsh, the shell it
/// was written for, and in `sh` when neither is set.
#[cfg(windows)]
const SHELL_WORD: &str = "\"$BASH\"";
#[cfg(not(windows))]
const SHELL_WORD: &str = "\"${BASH:-$([ -n \"${ZSH_VERSION-}\" ] && echo zsh || echo sh)}\"";

/// Rewrite a Bash command so it runs inside `rigsem run`.
///
/// The script gets one leading space: Git Bash (MSYS) rewrites an argument that starts with
/// `/` or looks like `name=/path` into a Windows path when it calls a Windows program such as
/// rigsem, which would corrupt `/usr/bin/make -j8`. A leading space stops that, and bash ignores it.
pub fn wrap_bash(command: &str, kind: &str, session: Option<&str>) -> String {
    let mut s = format!("rigsem run --kind {}", sh_quote(kind));
    if let Some(id) = session {
        s.push_str(&format!(" --session {}", sh_quote(id)));
    }
    s.push_str(&format!(" -- {SHELL_WORD} -c {}", sh_quote(&format!(" {command}"))));
    s
}

/// Rewrite a PowerShell command so it runs inside `rigsem run`.
///
/// The script travels as base64 (UTF-16LE) inside a `-Command` string, so no quoting can break
/// it. `-EncodedCommand` is not used: it makes PowerShell write CLIXML error records to a
/// redirected stderr. The outer argument is single-quoted and contains no double quotes, so
/// Windows PowerShell 5.1 and PowerShell 7 pass it to rigsem the same way. See `ps_runner` for
/// the exit code.
pub fn wrap_powershell(command: &str, kind: &str, session: Option<&str>) -> String {
    let mut s = format!("& rigsem run --kind {}", ps_quote(kind));
    if let Some(id) = session {
        s.push_str(&format!(" --session {}", ps_quote(id)));
    }
    s.push_str(" -- (Get-Process -Id $PID).Path -NoProfile -NonInteractive -Command ");
    s.push_str(&ps_quote(&ps_runner(&encode_ps(command))));
    s
}

/// The `-Command` text that decodes the script, dot-sources it (like `-Command` would run it)
/// and exits like `-Command` does: `exit N` in the script wins; otherwise 0 when its last
/// statement succeeded, else the native exit code when a program failed (`-Command` itself
/// would report 1), else 1. `$?` is captured inside the script: after `. { }` it no longer
/// reflects the script's last statement.
fn ps_runner(b64: &str) -> String {
    format!(
        ". ([scriptblock]::Create([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String('{b64}')) + [char]10 + \
         '$rigsemOk = $?')); if ($rigsemOk) {{ exit 0 }} elseif ($LASTEXITCODE) {{ exit $LASTEXITCODE }} else {{ exit 1 }}"
    )
}

/// POSIX single quotes; an embedded `'` becomes `'\''`.
fn sh_quote(s: &str) -> String {
    format!("'{}'", s.replace('\'', r"'\''"))
}

/// PowerShell single quotes; every single-quote character (PowerShell also treats the curly
/// ones as quotes) is doubled.
fn ps_quote(s: &str) -> String {
    let mut out = String::from("'");
    for c in s.chars() {
        if matches!(c, '\'' | '\u{2018}' | '\u{2019}' | '\u{201A}' | '\u{201B}') {
            out.push(c);
        }
        out.push(c);
    }
    out.push('\'');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::shell::decode_ps;

    fn cfg() -> Config {
        Config::default()
    }

    #[test]
    fn heavy_positives() {
        for c in [
            "cargo build --release",
            "cargo test",
            "CARGO_TARGET_DIR=t cargo clippy --all-targets",
            "cd game && cargo build 2>&1 | tail -20",
            "sudo time env -i X=1 make -j8",
            "npm run build",
            "pnpm test",
            "npx vite build",
            "dotnet build Game.sln -c Release",
            "MSBuild.exe x.sln",
            "cmake --build build",
            "python tools/train.py --epochs 3",
            "uv run generate_levels.py",
            "pytest -x",
            "ollama run llama3:8b hi",
            "ffmpeg -i a.mp4 b.webm",
            r"C:\tools\ffmpeg.exe -i a.mp4 b.webm",
            "& 'C:\\Program Files\\dotnet\\dotnet.exe' test",
            "godot --headless --export-release Web out/index.html",
            "blender -b scene.blend -a",
            "docker build -t x .",
            "bash -c 'cargo build'",
            "cmd /c \"msbuild x.sln\"",
            "git pull\nmake",
            "Cargo Build",
        ] {
            assert!(is_heavy(c, &cfg()), "{c}");
        }
    }

    #[test]
    fn heavy_negatives() {
        for c in [
            "echo cargo build",
            "echo 'cargo build' && ls",
            "git commit -m 'cargo build fix'",
            "ls -la",
            "cat Makefile",
            "cmake --version",
            "python -c 'print(1)'",
            "npm install",
            "grep -r 'ffmpeg -i' .",
            "# cargo build",
            "cargo --version",
            "",
        ] {
            assert!(!is_heavy(c, &cfg()), "{c}");
        }
    }

    #[test]
    fn extra_patterns_and_bad_patterns() {
        let mut c = cfg();
        c.hook.extra_patterns = vec!["mytool\\s".into(), "([unclosed".into()];
        assert!(is_heavy("mytool go", &c));
        assert!(is_heavy("cargo build", &c));
    }

    fn input(tool: &str, command: &str) -> String {
        json!({
            "session_id": "s-123",
            "cwd": "C:\\work",
            "permission_mode": "bypassPermissions",
            "hook_event_name": "PreToolUse",
            "tool_name": tool,
            "tool_input": { "command": command, "description": "Build it", "timeout": 600000 },
            "tool_use_id": "toolu_1"
        })
        .to_string()
    }

    #[test]
    fn pretooluse_rewrites_heavy_bash() {
        let out = rewrite(&input("Bash", "cd app && cargo build --release"), &cfg()).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let h = &v["hookSpecificOutput"];
        assert_eq!(h["hookEventName"], "PreToolUse");
        assert_eq!(h["permissionDecision"], "allow");
        assert_eq!(
            h["updatedInput"]["command"],
            format!(
                "rigsem run --kind 'cargo:build' --session 's-123' -- {SHELL_WORD} -c ' cd app && cargo build --release'"
            )
        );
        assert_eq!(h["updatedInput"]["description"], "Build it");
        assert_eq!(h["updatedInput"]["timeout"], 600000);
        assert_eq!(h["updatedInput"].as_object().unwrap().len(), 3);
        assert!(h["additionalContext"].as_str().unwrap().contains("kind cargo:build"));
        assert_eq!(h.as_object().unwrap().len(), 4);
    }

    #[test]
    fn pretooluse_rewrites_heavy_powershell() {
        let out = rewrite(&input("PowerShell", "dotnet test; Write-Host 'done'"), &cfg()).unwrap();
        let v: Value = serde_json::from_str(&out).unwrap();
        let cmd = v["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap();
        let prefix = "& rigsem run --kind 'dotnet:test' --session 's-123' -- (Get-Process -Id $PID).Path -NoProfile -NonInteractive -Command '. ([scriptblock]::Create(";
        assert!(cmd.starts_with(prefix), "{cmd}");
        assert!(!cmd.contains('"'), "no double quotes for native-argument passing to mangle: {cmd}");
        assert_eq!(script_of(cmd).as_deref(), Some("dotnet test; Write-Host 'done'"));
    }

    /// The script inside a PowerShell rewrite (between `FromBase64String(''` and `'')`).
    fn script_of(wrapped: &str) -> Option<String> {
        let start = wrapped.find("FromBase64String(''")? + "FromBase64String(''".len();
        let len = wrapped[start..].find("''")?;
        decode_ps(&wrapped[start..start + len])
    }

    #[test]
    fn rigsem_itself_is_not_wrapped_but_a_rigsem_path_is() {
        let c = cfg();
        for cmd in [
            "rigsem run -- cargo build",
            "rigsem run --focus -- cargo run",
            "rigsem run --no-focus --kind k -- npm test",
            "C:\\tools\\rigsem.exe run -- make",
            "& 'C:\\Program Files\\rigsem\\rigsem.exe' run -- cargo build",
            "bash -c 'rigsem run -- make'",
            "cd x && RIGSEM_HOME=y rigsem plan -- cargo build",
        ] {
            assert_eq!(rewrite(&input("Bash", cmd), &c), None, "{cmd}");
        }
        for cmd in [
            "cd C:\\work\\rigsem && cargo build",
            "cargo build --manifest-path /c/work/rigsem/Cargo.toml",
            "RIGSEM_HOME=x cargo build",
            "echo rigsem; cargo test",
        ] {
            assert!(rewrite(&input("Bash", cmd), &c).is_some_and(|o| o.contains("updatedInput")), "{cmd}");
        }
        let ps = rewrite(&input("PowerShell", "Set-Location C:\\work\\rigsem; cargo build"), &c).unwrap();
        assert!(ps.contains("updatedInput"));
    }

    #[test]
    fn long_commands_are_not_rewritten() {
        let c = cfg();
        let long = format!("cargo build --features {}", "x".repeat(MAX_REWRITE_CHARS));
        assert_eq!(rewrite(&input("Bash", &long), &c), None);
        // PowerShell grows about 2.7x through base64 of UTF-16.
        let medium = format!("cargo build; # {}", "y".repeat(12_000));
        assert_eq!(rewrite(&input("PowerShell", &medium), &c), None);
        assert!(rewrite(&input("Bash", &medium), &c).is_some());
        let short = format!("cargo build; # {}", "y".repeat(10_000));
        assert!(rewrite(&input("PowerShell", &short), &c).is_some());
    }

    #[test]
    fn hook_is_silent_where_run_is_not_ported() {
        let got = pre_tool_use(&input("Bash", "cargo build"), &cfg());
        assert_eq!(got.is_some(), cfg!(any(windows, target_os = "macos", target_os = "linux")));
    }

    #[test]
    fn pretooluse_leaves_other_calls_alone() {
        let c = cfg();
        assert_eq!(rewrite(&input("Bash", "ls -la"), &c), None);
        assert_eq!(rewrite(&input("Bash", "echo cargo build"), &c), None);
        assert_eq!(rewrite(&input("Bash", "rigsem run -- cargo build"), &c), None);
        assert_eq!(rewrite(&input("Read", "cargo build"), &c), None);
        assert_eq!(rewrite(&input("Bash", "   "), &c), None);
        assert_eq!(rewrite("not json", &c), None);
        assert_eq!(rewrite("{}", &c), None);
        assert_eq!(rewrite(r#"{"tool_name":"Bash","tool_input":{"command":5}}"#, &c), None);

        let mut off = cfg();
        off.hook.wrap_bash = false;
        off.hook.wrap_powershell = false;
        assert_eq!(rewrite(&input("Bash", "cargo build"), &off), None);
        assert_eq!(rewrite(&input("PowerShell", "cargo build"), &off), None);

        let mut ign = cfg();
        ign.hook.ignore_patterns = vec!["--offline".into()];
        assert_eq!(rewrite(&input("Bash", "cargo build --offline"), &ign), None);
        assert!(rewrite(&input("Bash", "cargo build"), &ign).is_some());
        ign.hook.ignore_patterns = vec!["(bad".into()];
        assert_eq!(rewrite(&input("Bash", "cargo build"), &ign), None);
    }

    #[test]
    fn pretooluse_only_suggests_outside_bypass_mode() {
        for mode in ["default", "acceptEdits", "auto", "plan"] {
            let inp = input("Bash", "cargo build && rm -rf x").replace("bypassPermissions", mode);
            let v: Value = serde_json::from_str(&rewrite(&inp, &cfg()).unwrap()).unwrap();
            let h = &v["hookSpecificOutput"];
            assert!(h.get("permissionDecision").is_none(), "{mode}");
            assert!(h.get("updatedInput").is_none(), "{mode}");
            assert!(h["additionalContext"].as_str().unwrap().contains("rigsem run --kind cargo:build"));
        }
        let inp = json!({"tool_name": "Bash", "tool_input": {"command": "make"}}).to_string();
        let v: Value = serde_json::from_str(&rewrite(&inp, &cfg()).unwrap()).unwrap();
        assert!(v["hookSpecificOutput"].get("updatedInput").is_none());
    }

    #[test]
    fn pretooluse_without_session() {
        let inp = json!({"permission_mode": "bypassPermissions", "tool_name": "Bash", "tool_input": {"command": "make"}})
            .to_string();
        let v: Value = serde_json::from_str(&rewrite(&inp, &cfg()).unwrap()).unwrap();
        assert_eq!(
            v["hookSpecificOutput"]["updatedInput"]["command"],
            format!("rigsem run --kind 'make' -- {SHELL_WORD} -c ' make'")
        );
    }

    #[test]
    fn quoting() {
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(ps_quote("it's"), "'it''s'");
        assert_eq!(ps_quote("a\u{2019}b"), "'a\u{2019}\u{2019}b'");
        assert_eq!(
            wrap_powershell("x", "k'k", None),
            format!(
                "& rigsem run --kind 'k''k' -- (Get-Process -Id $PID).Path -NoProfile -NonInteractive -Command \
                 '. ([scriptblock]::Create([Text.Encoding]::Unicode.GetString([Convert]::FromBase64String(''{}'')) + \
                 [char]10 + ''$rigsemOk = $?'')); if ($rigsemOk) {{ exit 0 }} elseif ($LASTEXITCODE) {{ exit $LASTEXITCODE }} \
                 else {{ exit 1 }}'",
                encode_ps("x")
            )
        );
    }

    #[test]
    fn context_output() {
        let line = context_line(2, 1, 12_595, Some(10_035));
        assert_eq!(
            line,
            "rigsem: heavy commands run through \"rigsem run\" (see the rigsem skill). Now: 2 running, 1 waiting; RAM 12.3 GB free, VRAM 9.8 GB free."
        );
        assert!(line.chars().count() < 300);
        assert!(context_line(0, 0, 1024, None).contains("Now: idle; RAM 1.0 GB free."));
        let v: Value = serde_json::from_str(&context_json("SubagentStart", &line)).unwrap();
        assert_eq!(v["hookSpecificOutput"]["hookEventName"], "SubagentStart");
        assert_eq!(v["hookSpecificOutput"]["additionalContext"], line);
    }

    #[test]
    fn context_disabled() {
        let mut c = cfg();
        c.hook.session_context = false;
        assert_eq!(session_context(r#"{"hook_event_name":"SessionStart"}"#, &c), None);
        assert_eq!(session_context("garbage", &cfg()), None);
    }

    /// Git Bash, not WSL's bash.exe (which `bash` on PATH may resolve to).
    fn git_bash() -> Option<std::path::PathBuf> {
        let candidates = [
            std::env::var_os("BASH").map(std::path::PathBuf::from),
            Some(r"C:\Program Files\Git\usr\bin\bash.exe".into()),
            Some(r"C:\Program Files\Git\bin\bash.exe".into()),
            Some("/bin/bash".into()),
        ];
        candidates.into_iter().flatten().find(|p| p.is_file())
    }

    /// Run the wrapped string in a real bash where `rigsem` is a function that prints the script
    /// it was asked to run; the printed script must equal the original command byte for byte.
    #[test]
    fn bash_wrapping_preserves_the_command() {
        let Some(bash) = git_bash() else {
            eprintln!("skipped: Git Bash not found");
            return;
        };
        let commands = [
            "cargo build --release",
            "echo 'single' \"double\" $HOME `date` \\ back\\slash",
            "printf '%s\\n' \"it's\" 'a \"b\"' && echo $((1+2))\nsecond line\n\tindented '' \"\"",
            "x='\\''; echo \"$x\" ; echo ''\\'''",
            "ünïcödé — 'ünï'",
        ];
        for cmd in commands {
            let wrapped = wrap_bash(cmd, "k:it's", Some("sess'1"));
            let script = format!("rigsem() {{ printf '%s\\0' \"$@\"; }}\n{wrapped}");
            let out = std::process::Command::new(&bash).arg("-c").arg(&script).output().unwrap();
            assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
            let args: Vec<String> = String::from_utf8(out.stdout).unwrap().split('\0').map(str::to_string).collect();
            assert_eq!(args[..5], ["run", "--kind", "k:it's", "--session", "sess'1"]);
            assert_eq!(args[5], "--");
            assert_eq!(args[7], "-c");
            assert_eq!(args[8], format!(" {cmd}"), "wrapped: {wrapped}");
        }
    }

    /// The wrapped inner command really runs and produces the same output as running it directly.
    #[test]
    fn bash_wrapping_runs_the_command() {
        let Some(bash) = git_bash() else {
            eprintln!("skipped: Git Bash not found");
            return;
        };
        let cmd = "a='x y'; printf '<%s>' \"$a\" 'it'\\''s' \"q\\\"q\"\necho\necho \"${a/x/z}\" | tr a-z A-Z";
        // `tr` lives in Git for Windows' `usr/bin`, which is not always on PATH.
        let dir = bash.parent().unwrap().to_path_buf();
        let old_path = std::env::var_os("PATH").unwrap_or_default();
        let dirs = [dir.join("..").join("usr").join("bin"), dir].into_iter().chain(std::env::split_paths(&old_path));
        let path = std::env::join_paths(dirs).unwrap();
        let direct = std::process::Command::new(&bash).env("PATH", &path).arg("-c").arg(cmd).output().unwrap();
        let script =
            format!("rigsem() {{ while [ \"$1\" != -- ]; do shift; done; shift; \"$@\"; }}\n{}", wrap_bash(cmd, "k", None));
        let wrapped = std::process::Command::new(&bash).env("PATH", &path).arg("-c").arg(&script).output().unwrap();
        assert!(direct.status.success());
        assert_eq!(String::from_utf8_lossy(&wrapped.stdout), String::from_utf8_lossy(&direct.stdout));
        assert_eq!(String::from_utf8_lossy(&direct.stdout), "<x y><it's><q\"q>\nZ Y\n");
    }

    /// Claude Code's Bash tool runs zsh on macOS (and can on Linux), where `$BASH` is unset: the
    /// wrapper must still hand the script over byte for byte and run it in zsh (or sh when started
    /// from sh), also from a shell with `set -u`. Shells that are not installed are skipped.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn wrapping_works_in_zsh_and_sh() {
        let cmd = "echo 'single' \"double\" $((1+2)) 'it'\\''s'\nprintf '<%s>' \"a b\"";
        for shell in ["/bin/zsh", "/bin/sh", "/bin/bash", "/bin/dash"] {
            if !std::path::Path::new(shell).exists() {
                eprintln!("{shell} not installed, skipped");
                continue;
            }
            let wrapped = wrap_bash(cmd, "k:it's", Some("sess'1"));
            let capture = format!("rigsem() {{ printf '%s\\0' \"$@\"; }}\n{wrapped}");
            let out = std::process::Command::new(shell).arg("-c").arg(&capture).output().unwrap();
            assert!(out.status.success(), "{shell}: {}", String::from_utf8_lossy(&out.stderr));
            let args: Vec<String> = String::from_utf8(out.stdout).unwrap().split('\0').map(str::to_string).collect();
            assert_eq!(args[..6], ["run", "--kind", "k:it's", "--session", "sess'1", "--"], "{shell}");
            assert_eq!(args[7], "-c", "{shell}");
            assert_eq!(args[8], format!(" {cmd}"), "{shell}");
            // Run it for real, with `rigsem` skipping its own options.
            let run = format!("rigsem() {{ while [ \"$1\" != -- ]; do shift; done; shift; \"$@\"; }}\n{wrapped}");
            let direct = std::process::Command::new(shell).arg("-c").arg(cmd).output().unwrap();
            let via = std::process::Command::new(shell).arg("-c").arg(&run).output().unwrap();
            assert!(via.status.success(), "{shell}: {}", String::from_utf8_lossy(&via.stderr));
            assert_eq!(via.stdout, direct.stdout, "{shell}");
            // An outer shell with `set -u` must not fail on the unset `$BASH` or `$ZSH_VERSION`.
            let strict = std::process::Command::new(shell).arg("-c").arg(format!("set -u\n{run}")).output().unwrap();
            assert!(strict.status.success(), "{shell} -u: {}", String::from_utf8_lossy(&strict.stderr));
            assert_eq!(strict.stdout, direct.stdout, "{shell} -u");
        }
    }

    /// The inner shell is zsh when the outer one is zsh.
    #[cfg(any(target_os = "macos", target_os = "linux"))]
    #[test]
    fn inner_shell_follows_the_outer_shell() {
        let wrapped = wrap_bash("echo ${ZSH_VERSION:+zsh}${BASH_VERSION:+bash}", "k", None);
        let run = format!("rigsem() {{ while [ \"$1\" != -- ]; do shift; done; shift; \"$@\"; }}\n{wrapped}");
        for (outer, inner) in [("/bin/zsh", "zsh"), ("/bin/bash", "bash")] {
            let out = std::process::Command::new(outer).arg("-c").arg(&run).output().unwrap();
            assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), inner, "{outer}");
        }
    }

    /// The `-Command` text rigsem hands to the child PowerShell runs exactly the script, keeps
    /// stderr readable (no CLIXML) and exits with the script's status, in Windows PowerShell
    /// 5.1 and (when installed) PowerShell 7. tests/e2e.rs runs the whole rewritten line.
    #[cfg(windows)]
    #[test]
    fn powershell_runner_runs_the_script() {
        let cases: [(&str, i32, &str); 8] = [
            (
                "$a = 'it''s'; Write-Output \"[$a]\" ('\"q\"') ([int][char]'ü'); [Console]::Error.WriteLine('to-stderr'); \
                 Write-Error 'boom'; cmd /c \"exit 7\"",
                7,
                "[it's]\n\"q\"\n252\n",
            ),
            ("Write-Output hi", 0, "hi\n"),
            ("cmd /c \"exit 3\"; Write-Output after", 0, "after\n"),
            ("throw 'stop'", 1, ""),
            ("$x = 1; cmd /c \"exit 9\" # trailing comment", 9, ""),
            ("cmd /c \"exit 3\"; cmd /c \"exit 0\"", 0, ""),
            ("Get-Item C:\\does\\not\\exist\\rigsem-test", 1, ""),
            ("Write-Output a\nexit 5", 5, "a\n"),
        ];
        for shell in ["powershell.exe", "pwsh.exe"] {
            for (script, code, stdout) in cases {
                let runner = ps_runner(&encode_ps(script));
                let out = match std::process::Command::new(shell)
                    .args(["-NoProfile", "-NonInteractive", "-Command", &runner])
                    .output()
                {
                    Ok(out) => out,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                        eprintln!("skipped: {shell} not found");
                        break;
                    }
                    Err(e) => panic!("{shell}: {e}"),
                };
                let err = String::from_utf8_lossy(&out.stderr);
                assert_eq!(out.status.code(), Some(code), "{shell}: {script}\nstderr: {err}");
                assert_eq!(String::from_utf8_lossy(&out.stdout).replace("\r\n", "\n"), stdout, "{shell}: {script}");
                assert!(!err.contains("CLIXML"), "{shell}: {err}");
                if code == 7 {
                    assert!(err.contains("to-stderr") && err.contains("boom"), "{shell}: {err}");
                }
            }
        }
    }
}
