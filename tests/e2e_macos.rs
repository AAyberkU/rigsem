//! End-to-end tests of the `rigsem` binary on macOS. Each test gets its own RIGSEM_HOME
//! (config + database) in the temp directory, so tests can run in parallel.
#![cfg(target_os = "macos")]

use serde_json::Value;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::process::CommandExt;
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

    /// `rigsem hook ...` with `input` on stdin; returns its stdout.
    fn hook(&self, event: &str, input: &Value) -> Vec<u8> {
        let mut child = self.cmd(&["hook", event]).stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.as_mut().unwrap().write_all(input.to_string().as_bytes()).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        out.stdout
    }

    /// `rigsem run ...` in its own process group, like a job started from a terminal: a signal to
    /// the group reaches rigsem and the job together, as Ctrl+C does. Stdout is piped.
    fn spawn_in_group(&self, args: &[&str]) -> Child {
        let mut c = self.cmd(args);
        c.stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::piped());
        // SAFETY: setpgid is async-signal-safe and runs between fork and exec.
        unsafe {
            c.pre_exec(|| {
                libc::setpgid(0, 0);
                Ok(())
            });
        }
        c.spawn().unwrap()
    }
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Read one line from the child's stdout (the job prints "ready" once it runs).
fn wait_ready(child: &mut Child) {
    let mut line = String::new();
    BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
    assert_eq!(line.trim(), "ready");
}

/// Wait for the child (at most `WAIT_LIMIT`) and return its exit code and stderr.
fn finish(mut child: Child) -> (Option<i32>, String) {
    let deadline = Instant::now() + WAIT_LIMIT;
    while child.try_wait().unwrap().is_none() && Instant::now() < deadline {
        std::thread::yield_now();
        std::thread::park_timeout(Duration::from_millis(50));
    }
    let out = child.wait_with_output().unwrap();
    (out.status.code(), text(&out.stderr))
}

#[test]
fn run_passes_through_stdout_and_exit_code() {
    let home = Home::new("exit", "");
    let out = home.output(&["run", "--", "sh", "-c", "echo hello; echo oops >&2; exit 7"]);
    assert_eq!(out.status.code(), Some(7));
    assert_eq!(text(&out.stdout), "hello\n");
    let err = text(&out.stderr);
    assert!(err.contains("oops") && err.contains("rigsem: done") && err.contains("exit 7"), "{err}");
}

#[test]
fn run_missing_program_exits_127() {
    let home = Home::new("missing", "");
    let out = home.output(&["run", "--", "rigsem-no-such-program"]);
    assert_eq!(out.status.code(), Some(127));
    // A directory is not a program either.
    let out = home.output(&["run", "--", home.dir.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(127), "{}", text(&out.stderr));
}

#[test]
fn status_json_reports_the_apple_gpu_as_integrated() {
    let home = Home::new("status", "");
    let v = home.json(&["status", "--json"]);
    assert!(v["ram"]["total_mb"].as_u64().unwrap() > 1024);
    assert!(v["cpu"]["logical"].as_u64().unwrap() >= 1);
    if cfg!(target_arch = "aarch64") {
        assert_eq!(v["vram"]["integrated"], true);
        assert_eq!(v["vram"]["counts_as_ram"], true);
    }
}

#[test]
fn second_job_queues_until_the_first_finishes() {
    // A 2 GiB machine and 1 GiB per job: the second job has to wait.
    let home = Home::new("queue", "[ram]\ntotal_override_mb = 2048\n");
    let mut first = home.spawn_in_group(&["run", "--kind", "first", "--ram", "1G", "--", "sh", "-c", "echo ready; sleep 3"]);
    wait_ready(&mut first);
    let second = home.spawn_in_group(&["run", "--kind", "second", "--ram", "1G", "--", "true"]);
    let (code2, err2) = finish(second);
    assert_eq!(code2, Some(0), "{err2}");
    assert!(err2.contains("rigsem: queued second"), "{err2}");
    assert!(err2.contains("rigsem: started second after"), "{err2}");
    let (code1, _) = finish(first);
    assert_eq!(code1, Some(0));
}

/// Ctrl+C goes to the whole foreground process group: rigsem must survive it, and the exit code
/// of a job that handles the signal itself must come through.
#[test]
fn ctrl_c_is_handled_by_the_job_not_by_rigsem() {
    let home = Home::new("sigint-handled", "");
    let script = "trap 'exit 42' INT; echo ready; while :; do sleep 0.1; done";
    let mut child = home.spawn_in_group(&["run", "--", "sh", "-c", script]);
    wait_ready(&mut child);
    // SAFETY: signals the child's own process group, which holds rigsem and the job.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
    let (code, err) = finish(child);
    assert_eq!(code, Some(42), "{err}");
    assert!(err.contains("rigsem: done") && err.contains("exit 42"), "{err}");
}

/// A job that keeps the default SIGINT action dies of it: rigsem reports 128 + 2 like a shell
/// and still records the run. This also proves that rigsem's own "ignore" did not leak into the job.
#[test]
fn ctrl_c_kills_a_job_with_default_handling() {
    let home = Home::new("sigint-default", "");
    let mut child = home.spawn_in_group(&["run", "--kind", "sleeper", "--", "sh", "-c", "echo ready; exec sleep 30"]);
    wait_ready(&mut child);
    // SAFETY: signals the child's own process group, which holds rigsem and the job.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
    let (code, err) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    assert!(err.contains("rigsem: done sleeper") && err.contains("exit 130"), "{err}");
    let history = home.json(&["history", "--json"]);
    assert!(history.to_string().contains("sleeper"), "{history}");
}

#[test]
fn hook_wraps_heavy_commands_with_a_posix_shell_command() {
    let home = Home::new("hook", "");
    let heavy = serde_json::json!({
        "session_id": "s1", "permission_mode": "bypassPermissions", "tool_name": "Bash",
        "tool_input": { "command": "cd /tmp && cargo build" }
    });
    let v: Value = serde_json::from_slice(&home.hook("pretooluse", &heavy)).unwrap();
    let command = v["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap();
    assert!(command.starts_with("rigsem run --kind 'cargo:build' --session 's1' -- "), "{command}");
    assert!(!command.contains("Get-Process") && !command.contains("powershell"), "{command}");

    let light = serde_json::json!({ "tool_name": "Bash", "tool_input": { "command": "ls -la" } });
    assert!(home.hook("pretooluse", &light).is_empty());
}

/// The `pmset -g assertions` line of a rigsem power assertion for `kind`, if one is held.
fn awake_assertion(kind: &str) -> Option<String> {
    let out = Command::new("pmset").args(["-g", "assertions"]).output().ok()?;
    let name = format!("named: \"rigsem: {kind}\"");
    String::from_utf8_lossy(&out.stdout).lines().find(|l| l.contains(&name)).map(|l| l.trim().to_string())
}

/// Poll until `awake_assertion` equals `want` (present or not) or `WAIT_LIMIT` passes.
fn wait_assertion(kind: &str, want: bool) -> Option<String> {
    let start = Instant::now();
    loop {
        let found = awake_assertion(kind);
        if found.is_some() == want || start.elapsed() > WAIT_LIMIT {
            return found;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

#[test]
fn keep_awake_flag_holds_a_power_assertion_only_while_the_job_runs() {
    let home = Home::new("awake-flag", "");
    let kind = format!("e2e-awake-{}", std::process::id());
    let mut child = home.spawn_in_group(&["run", "--kind", &kind, "--keep-awake", "--", "sleep", "4"]);
    let line = wait_assertion(&kind, true).expect("assertion not held while the job runs");
    assert!(line.contains("PreventUserIdleSystemSleep"), "{line}");
    assert!(!line.contains("PreventUserIdleDisplaySleep"), "{line}");
    let status = child.wait().unwrap();
    assert!(status.success());
    assert_eq!(awake_assertion(&kind), None, "assertion still held after the job ended");
}

#[test]
fn keep_awake_config_key_holds_a_power_assertion() {
    let home = Home::new("awake-config", "[macos]\nkeep_awake = true\n");
    let kind = format!("e2e-awake-cfg-{}", std::process::id());
    let mut child = home.spawn_in_group(&["run", "--kind", &kind, "--", "sleep", "4"]);
    assert!(wait_assertion(&kind, true).is_some(), "assertion not held with macos.keep_awake = true");
    assert!(child.wait().unwrap().success());
    assert_eq!(awake_assertion(&kind), None);
}

#[test]
fn no_power_assertion_by_default() {
    let home = Home::new("awake-off", "");
    let kind = format!("e2e-awake-off-{}", std::process::id());
    let mut child = home.spawn_in_group(&["run", "--kind", &kind, "--", "sleep", "2"]);
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(awake_assertion(&kind), None, "an assertion is held without the opt-in");
    assert!(child.wait().unwrap().success());
}

#[test]
fn doctor_reports_whether_power_assertions_can_be_created() {
    let home = Home::new("awake-doctor", "");
    let out = home.output(&["doctor", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = v.to_string();
    assert!(text.contains("keep-awake"), "{text}");
}
