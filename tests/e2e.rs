//! End-to-end tests of the `rigsem` binary on Windows. Each test gets its own RIGSEM_HOME
//! (config + database) in the temp directory, so tests can run in parallel.
#![cfg(windows)]

use serde_json::{Value, json};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const WAIT_LIMIT: Duration = Duration::from_secs(30);

struct Home {
    dir: PathBuf,
}

impl Home {
    fn new(name: &str, config: &str) -> Home {
        let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
        let dir = std::env::temp_dir().join(format!("rigsem-e2e-{name}-{}-{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let base = "[queue]\npoll_ms = 200\nnotify_every_s = 0\n";
        std::fs::write(dir.join("config.toml"), format!("{base}{config}")).unwrap();
        Home { dir }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rigsem"));
        c.env("RIGSEM_HOME", &self.dir).args(args);
        c
    }

    fn output(&self, args: &[&str]) -> Output {
        self.cmd(args).stdin(Stdio::null()).output().unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let out = self.output(args);
        assert!(out.status.success(), "{args:?}: {}", String::from_utf8_lossy(&out.stderr));
        serde_json::from_slice(&out.stdout).unwrap()
    }

    /// `rigsem run ... -- ping` in the background: a child that sleeps about `secs` seconds.
    fn spawn_sleep(&self, flags: &[&str], secs: u32) -> Child {
        let n = (secs + 1).to_string();
        let mut args = vec!["run"];
        args.extend_from_slice(flags);
        args.extend_from_slice(&["--", "ping", "-n", &n, "127.0.0.1"]);
        self.cmd(&args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap()
    }

    /// Poll `rigsem status --json` until `pred` holds.
    fn wait_status(&self, what: &str, pred: impl Fn(&Value) -> bool) -> Value {
        let start = Instant::now();
        loop {
            let s = self.json(&["status", "--json"]);
            if pred(&s) {
                return s;
            }
            assert!(start.elapsed() < WAIT_LIMIT, "timed out waiting for {what}; last status: {s}");
            std::thread::sleep(Duration::from_millis(100));
        }
    }

    fn hook(&self, event: &str, input: &str) -> Output {
        let mut child =
            self.cmd(&["hook", event]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
        child.wait_with_output().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn kinds_in(status: &Value, list: &str) -> Vec<String> {
    status[list]
        .as_array()
        .map_or_else(Vec::new, |a| a.iter().filter_map(|t| t["kind"].as_str().map(str::to_string)).collect())
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn run_passes_through_stdout_and_exit_code() {
    let home = Home::new("passthrough", "");
    let out = home.output(&["run", "--", "cmd", "/c", "echo", "hello-from-child"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert_eq!(text(&out.stdout).trim(), "hello-from-child");
    assert!(text(&out.stderr).contains("rigsem: done echo in "), "{}", text(&out.stderr));

    let out = home.output(&["run", "--quiet", "--", "cmd", "/c", "exit", "3"]);
    assert_eq!(out.status.code(), Some(3));
    assert!(!text(&out.stderr).contains("rigsem: done"), "{}", text(&out.stderr));
}

#[test]
fn run_missing_program_exits_127() {
    let home = Home::new("missing", "");
    let out = home.output(&["run", "--", "rigsem-no-such-program-xyz"]);
    assert_eq!(out.status.code(), Some(127));
    assert!(text(&out.stderr).contains("rigsem: error: program not found"), "{}", text(&out.stderr));
}

#[test]
fn status_shows_a_running_job() {
    let home = Home::new("status", "");
    let mut job = home.spawn_sleep(&["--kind", "e2e:hold"], 4);
    let s = home.wait_status("e2e:hold running", |s| kinds_in(s, "running").contains(&"e2e:hold".to_string()));
    assert_eq!(s["idle"], false);
    let text_status = text(&home.output(&["status"]).stdout);
    assert!(text_status.contains("running  #") && text_status.contains("e2e:hold"), "{text_status}");
    assert!(job.wait().unwrap().success());
    let s = home.json(&["status", "--json"]);
    assert_eq!(s["idle"], true, "{s}");
}

#[test]
fn second_job_queues_until_the_first_finishes() {
    // 2 GiB usable RAM: one 1.5 GiB job fits, two do not.
    let home = Home::new("queue", "[ram]\nmargin_percent = 0.0\ntotal_override_mb = 2048\n");
    let mut a = home.spawn_sleep(&["--kind", "e2e:a", "--ram", "1536M"], 4);
    home.wait_status("e2e:a running", |s| kinds_in(s, "running").contains(&"e2e:a".to_string()));
    let b = home.spawn_sleep(&["--kind", "e2e:b", "--ram", "1536M"], 1);
    let s = home.wait_status("e2e:b waiting", |s| kinds_in(s, "waiting").contains(&"e2e:b".to_string()));
    assert!(s["waiting"][0]["reasons"].as_array().is_some_and(|r| !r.is_empty()), "{s}");
    assert_eq!(kinds_in(&s, "running"), ["e2e:a"]);

    assert!(a.wait().unwrap().success());
    let b = b.wait_with_output().unwrap();
    assert!(b.status.success());
    let err = text(&b.stderr);
    assert!(err.contains("rigsem: queued e2e:b (position 1 of 1): "), "{err}");
    assert!(err.contains("rigsem: started e2e:b after "), "{err}");
    assert!(err.contains("rigsem: done e2e:b in "), "{err}");
}

#[test]
fn history_records_a_run() {
    let home = Home::new("history", "");
    let out = home.output(&["run", "--kind", "e2e:hist", "--", "cmd", "/c", "exit", "0"]);
    assert!(out.status.success(), "{}", text(&out.stderr));

    let all = home.json(&["history", "--json"]);
    let kinds = all["kinds"].as_array().unwrap();
    assert!(kinds.iter().any(|k| k["kind"] == "e2e:hist" && k["runs"] == 1), "{all}");

    let one = home.json(&["history", "e2e:hist", "--json"]);
    assert_eq!(one["runs"].as_array().unwrap().len(), 1, "{one}");
    assert_eq!(one["runs"][0]["exit_code"], 0);
    assert_eq!(one["plan"]["source"], "history");

    let forgot = home.output(&["forget", "e2e:hist"]);
    assert_eq!(text(&forgot.stdout).trim(), "rigsem: forgot e2e:hist (1 run)");
    let empty = home.json(&["history", "e2e:hist", "--json"]);
    assert_eq!(empty["runs"].as_array().unwrap().len(), 0);
}

#[test]
fn plan_does_not_run_anything() {
    let home = Home::new("plan", "");
    let p = home.json(&["plan", "--json", "--ram", "2G", "--", "cargo", "build", "--release"]);
    assert_eq!(p["kind"], "cargo:build");
    assert_eq!(p["plan"]["source"], "declared");
    assert_eq!(p["plan"]["resources"]["ram_mb"], 2048);
    assert_eq!(p["would_start"], true);
    let s = home.json(&["status", "--json"]);
    assert_eq!(s["idle"], true);
}

#[test]
fn hook_rewrites_heavy_commands_only() {
    let home = Home::new("hook", "");
    let input = |cmd: &str| {
        json!({
            "session_id": "sess-1",
            "cwd": "C:\\work",
            "permission_mode": "bypassPermissions",
            "hook_event_name": "PreToolUse",
            "tool_name": "Bash",
            "tool_input": { "command": cmd, "description": "build" },
            "tool_use_id": "toolu_1"
        })
        .to_string()
    };
    let out = home.hook("pretooluse", &input("cargo build --release"));
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let h = &v["hookSpecificOutput"];
    assert_eq!(h["permissionDecision"], "allow");
    assert_eq!(
        h["updatedInput"]["command"],
        "rigsem run --kind 'cargo:build' --session 'sess-1' -- \"$BASH\" -c ' cargo build --release'"
    );
    assert_eq!(h["updatedInput"]["description"], "build");

    let out = home.hook("pretooluse", &input("ls -la"));
    assert!(out.status.success());
    assert!(out.stdout.is_empty(), "{}", text(&out.stdout));

    let out = home.hook("pretooluse", "this is not json");
    assert!(out.status.success());
    assert!(out.stdout.is_empty());
}

#[test]
fn version_and_config() {
    let home = Home::new("config", "");
    let v = home.output(&["--version"]);
    assert!(text(&v.stdout).starts_with("rigsem "), "{}", text(&v.stdout));
    let p = home.output(&["config", "path"]);
    assert_eq!(PathBuf::from(text(&p.stdout).trim()), home.dir.join("config.toml"));
    let init = home.output(&["config", "init"]);
    assert!(text(&init.stdout).contains("already exists"));
    let show = home.output(&["config", "show"]);
    assert!(text(&show.stdout).contains("poll_ms = 200"), "{}", text(&show.stdout));
}

/// Git Bash, not WSL's bash.exe.
fn git_bash() -> Option<PathBuf> {
    [r"C:\Program Files\Git\usr\bin\bash.exe", r"C:\Program Files\Git\bin\bash.exe"]
        .into_iter()
        .map(PathBuf::from)
        .find(|p| p.is_file())
}

/// The hook's rewrite, run by a real Git Bash calling the real rigsem.exe: the inner command
/// (quotes, `$`, an absolute POSIX path that MSYS would convert) must reach bash unchanged.
#[test]
fn hook_rewrite_runs_in_git_bash() {
    let Some(bash) = git_bash() else {
        eprintln!("skipped: Git Bash not found");
        return;
    };
    let home = Home::new("gitbash", "[hook]\nextra_patterns = ['printf\\s']\n");
    let inner = r#"/usr/bin/printf '%s|' "a b" 'it'\''s' "$((1+2))" X=/tmp/y"#;
    let input = json!({ "session_id": "s", "permission_mode": "bypassPermissions", "tool_name": "Bash", "tool_input": { "command": inner } })
        .to_string();
    let out = home.hook("pretooluse", &input);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let wrapped = v["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap().to_string();
    assert!(wrapped.starts_with("rigsem run --kind 'printf' --session 's' -- "), "{wrapped}");

    let exe_dir = PathBuf::from(env!("CARGO_BIN_EXE_rigsem")).parent().unwrap().to_path_buf();
    let path = std::env::join_paths(
        std::iter::once(exe_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
    )
    .unwrap();
    let run = Command::new(&bash)
        .args(["-c", &wrapped])
        .env("PATH", path)
        .env("RIGSEM_HOME", &home.dir)
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert!(run.status.success(), "{}", text(&run.stderr));
    assert_eq!(text(&run.stdout), "a b|it's|3|X=/tmp/y|");
    assert!(text(&run.stderr).contains("rigsem: done printf in "), "{}", text(&run.stderr));
}
