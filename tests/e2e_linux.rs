//! End-to-end tests of the `rigsem` binary on Linux. Each test gets its own RIGSEM_HOME
//! (config + database) in the temp directory, so tests can run in parallel.
#![cfg(target_os = "linux")]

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

/// The Windows window flags and config key are accepted and change nothing here.
#[test]
fn windows_focus_flags_are_no_ops() {
    let home = Home::new("focus", "[windows]\nbackground_windows = false\n");
    for flag in ["--focus", "--no-focus"] {
        let out = home.output(&["run", "--quiet", flag, "--", "sh", "-c", "echo hi; exit 4"]);
        assert_eq!(out.status.code(), Some(4), "{flag}: {}", text(&out.stderr));
        assert_eq!(text(&out.stdout), "hi\n", "{flag}");
    }
}

#[test]
fn run_missing_program_exits_127() {
    let home = Home::new("missing", "");
    let out = home.output(&["run", "--", "rigsem-no-such-program"]);
    assert_eq!(out.status.code(), Some(127));
    // A directory is not a program either.
    let out = home.output(&["run", "--", home.dir.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(127), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("rigsem: error: program not found"), "{}", text(&out.stderr));
}

#[test]
fn run_of_a_file_without_execute_bit_says_why_once() {
    let home = Home::new("noexec", "");
    let file = home.dir.join("notes.txt");
    std::fs::write(&file, "x").unwrap();
    let out = home.output(&["run", "--", file.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert_eq!(err.matches("cannot start").count(), 1, "{err}");
    assert!(err.contains("Permission denied"), "{err}");
}

#[test]
fn status_json_reports_the_machine() {
    let home = Home::new("status", "");
    let v = home.json(&["status", "--json"]);
    assert!(v["ram"]["total_mb"].as_u64().unwrap() > 256);
    assert_eq!(v["cpu"]["logical"].as_u64().unwrap() as usize, std::thread::available_parallelism().unwrap().get());
    // A GPU, when there is one, is either discrete with dedicated memory or counts as RAM.
    if let Some(total) = v["vram"]["total_mb"].as_u64() {
        assert!(total > 0 || v["vram"]["counts_as_ram"] == true, "{v}");
    }
}

/// The job and everything it starts run at nice +10 and best-effort I/O level 7.
#[test]
fn job_runs_at_background_priority() {
    let home = Home::new("priority", "");
    let own_nice: i32 = std::fs::read_to_string("/proc/self/stat")
        .unwrap()
        .rsplit(')')
        .next()
        .unwrap()
        .split_whitespace()
        .nth(16)
        .unwrap()
        .parse()
        .unwrap();
    // awk reads its own stat: a grandchild of rigsem, so this also shows the priority is inherited.
    let out = home.output(&["run", "--quiet", "--", "sh", "-c", "awk '{print $19}' /proc/self/stat; ionice -p $$"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let stdout = text(&out.stdout);
    let mut lines = stdout.lines();
    assert_eq!(lines.next().unwrap().trim().parse::<i32>().unwrap(), own_nice.max(10), "{stdout}");
    let io = lines.next().unwrap_or_default();
    assert!(io.contains("best-effort: prio 7") || io.contains("idle"), "{stdout}");
}

/// The memory of a child is measured and remembered for the kind.
#[test]
fn memory_of_the_tree_is_recorded() {
    let home = Home::new("memory", "");
    let script = "python3 -c 'import time; b = bytearray(300 << 20); b[::4096] = b\"x\" * len(b[::4096]); time.sleep(2.5)'";
    let out = home.output(&["run", "--kind", "mem", "--", "sh", "-c", script]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let v = home.json(&["history", "mem", "--json"]);
    let peak = v["runs"][0]["peak_ram_mb"].as_u64().unwrap();
    assert!((250..1024).contains(&peak), "{v}");
}

#[test]
fn signal_death_exits_128_plus_signal() {
    let home = Home::new("sigterm", "");
    let out = home.output(&["run", "--", "sh", "-c", "kill -TERM $$; sleep 5"]);
    assert_eq!(out.status.code(), Some(143), "{}", text(&out.stderr));
}

/// A rigsem started with SIGCHLD ignored (an ignored signal survives exec) still gets the job's
/// exit code: otherwise the kernel reaps the job itself and `wait4` fails.
#[test]
fn ignored_sigchld_keeps_the_exit_code() {
    let home = Home::new("sigchld", "");
    let mut c = home.cmd(&["run", "--", "sh", "-c", "exit 5"]);
    // SAFETY: signal is async-signal-safe and runs between fork and exec.
    unsafe {
        c.pre_exec(|| {
            libc::signal(libc::SIGCHLD, libc::SIG_IGN);
            Ok(())
        });
    }
    let out = c.stdin(Stdio::null()).output().unwrap();
    assert_eq!(out.status.code(), Some(5), "{}", text(&out.stderr));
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

const SCOPE_ON: &str = "[linux]\nsystemd_scope = true\n";

/// With `linux.systemd_scope` the job runs in a `background.slice` scope where a systemd user
/// manager is reachable, and otherwise exactly where rigsem runs (silently, no warning). The exit
/// code and the measurement come through either way.
#[test]
fn systemd_scope_runs_the_job_or_falls_back_silently() {
    let home = Home::new("scope", SCOPE_ON);
    let own = std::fs::read_to_string("/proc/self/cgroup").unwrap();
    let own = own.lines().find(|l| l.starts_with("0::")).unwrap_or_default().to_string();
    let out = home.output(&["run", "--kind", "scoped", "--", "sh", "-c", "grep '^0::' /proc/self/cgroup; exit 7"]);
    assert_eq!(out.status.code(), Some(7));
    let (stdout, err) = (text(&out.stdout), text(&out.stderr));
    let line = stdout.trim();
    assert!(line.contains("/background.slice/rigsem-") || line == own, "job in {line}, rigsem in {own}");
    assert!(!err.contains("warning"), "{err}");
    assert!(err.contains("rigsem: done scoped") && err.contains("exit 7"), "{err}");
    // Without a session bus there is never a scope, and still no warning.
    let out = home
        .cmd(&["run", "--", "sh", "-c", "grep '^0::' /proc/self/cgroup"])
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("XDG_RUNTIME_DIR")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(0));
    assert_eq!(text(&out.stdout).trim(), own);
    assert!(!text(&out.stderr).contains("warning"), "{}", text(&out.stderr));
}

/// Ctrl+C reaches a job in its own scope as it does without one: the scope does not change the
/// process group.
#[test]
fn ctrl_c_reaches_a_job_in_a_systemd_scope() {
    let home = Home::new("scope-sigint", SCOPE_ON);
    let mut child = home.spawn_in_group(&["run", "--kind", "scoped-sleeper", "--", "sh", "-c", "echo ready; exec sleep 30"]);
    wait_ready(&mut child);
    // SAFETY: signals the child's own process group, which holds rigsem and the job.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
    let (code, err) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    assert!(err.contains("rigsem: done scoped-sleeper") && err.contains("exit 130"), "{err}");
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

#[test]
fn a_job_shorter_than_the_sampling_interval_has_its_memory_measured() {
    let home = Home::new("short", "");
    // dd fills a large buffer and blocks writing it into a pipe nobody reads, so it holds the
    // memory for about 0.4 s and exits, well before the first full sample at 1 s.
    let script = "dd if=/dev/zero bs=209715200 count=1 2>/dev/null | sleep 0.4";
    let out = home.output(&["run", "--kind", "e2e:short", "--", "sh", "-c", script]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let h = home.json(&["history", "e2e:short", "--json"]);
    let peak = h["runs"][0]["peak_ram_mb"].as_u64().unwrap();
    assert!(peak >= 32, "a short job was learned as {peak} MB: {h}");
}

#[test]
fn max_run_time_stops_the_whole_tree_with_exit_124() {
    let home = Home::new("maxtime", "");
    let started = std::time::Instant::now();
    // The shell starts two `sleep 4321` children; none may outlive the stop.
    let out = home.output(&[
        "run",
        "--kind",
        "e2e:hang",
        "--max-time",
        "2s",
        "--",
        "sh",
        "-c",
        "sleep 4321 & sleep 4321; echo never",
    ]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(124), "{err}");
    assert!(started.elapsed() < Duration::from_secs(30), "took {:?}", started.elapsed());
    assert!(err.contains("rigsem: e2e:hang hit the max run time 2s, stopped"), "{err}");
    assert!(err.contains("rigsem: stopped e2e:hang in "), "{err}");
    assert!(!text(&out.stdout).contains("never"));
    assert_no_process("^sleep 4321$");

    let one = home.json(&["history", "e2e:hang", "--json"]);
    assert_eq!(one["runs"][0]["timed_out"], true, "{one}");
    assert_eq!(one["runs"][0]["exit_code"], 124, "{one}");
    // The planner did not learn from the stopped run.
    assert_ne!(one["plan"]["source"], "history", "{one}");
}

#[test]
fn a_job_under_the_max_run_time_is_unaffected() {
    let home = Home::new("maxtime-ok", "");
    let out = home.output(&["run", "--kind", "e2e:quick", "--max-time", "30s", "--", "sh", "-c", "echo fine; exit 3"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(text(&out.stdout), "fine\n");
    assert!(!err.contains("max run time") && err.contains("rigsem: done e2e:quick"), "{err}");
    let one = home.json(&["history", "e2e:quick", "--json"]);
    assert_eq!(one["runs"][0]["timed_out"], false, "{one}");
}

#[test]
fn config_default_max_run_time_and_the_flag_override() {
    let home = Home::new("maxtime-cfg", "[defaults]\nmax_run_s = 1\n");
    let out = home.output(&["run", "--kind", "e2e:cfg", "--", "sleep", "30"]);
    assert_eq!(out.status.code(), Some(124), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("hit the max run time 1s, stopped"), "{}", text(&out.stderr));
    // `--max-time 0` lifts the configured limit for one job.
    let out = home.output(&["run", "--kind", "e2e:cfg", "--max-time", "0", "--", "sleep", "2"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
}

#[test]
fn the_max_run_time_starts_when_the_job_is_admitted() {
    // 2 GiB usable RAM: one 1.5 GiB job fits, two do not.
    let home = Home::new("maxtime-queue", "[ram]\nmargin_percent = 0.0\ntotal_override_mb = 2048\n");
    let mut a = home
        .cmd(&["run", "--kind", "e2e:a", "--ram", "1536M", "--", "sleep", "4"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let start = Instant::now();
    loop {
        let s = home.json(&["status", "--json"]);
        if s["running"].as_array().is_some_and(|r| !r.is_empty()) {
            break;
        }
        assert!(start.elapsed() < WAIT_LIMIT, "e2e:a never started: {s}");
        std::thread::sleep(Duration::from_millis(100));
    }
    // B waits about 4 s in the queue, longer than its 2 s limit, then runs for 1 s.
    let b = home.output(&["run", "--kind", "e2e:b", "--ram", "1536M", "--max-time", "2s", "--", "sleep", "1"]);
    assert_eq!(b.status.code(), Some(0), "{}", text(&b.stderr));
    assert!(!text(&b.stderr).contains("max run time"), "{}", text(&b.stderr));
    assert!(a.wait().unwrap().success());
}

/// Whether a process with this PID still exists (`kill(pid, 0)`).
fn pid_exists(pid: &str) -> bool {
    let pid: libc::pid_t = pid.trim().parse().unwrap();
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// `pgrep -f <pattern>` finds nothing (skipped where pgrep is not installed).
fn assert_no_process(pattern: &str) {
    if let Ok(found) = Command::new("pgrep").args(["-f", pattern]).output() {
        assert_eq!(found.status.code(), Some(1), "survivors of {pattern}: {}", text(&found.stdout));
    }
}

#[test]
fn max_run_time_sends_sigterm_first_so_the_job_can_clean_up() {
    let home = Home::new("maxtime-term", "");
    let marker = home.dir.join("cleaned");
    // The shell keeps a background child and loops on short sleeps; on SIGTERM its trap writes
    // the marker and exits 0. The background child dies of the same SIGTERM.
    let script =
        format!("trap 'echo cleaned > \"{}\"; exit 0' TERM; sleep 4323 & while :; do sleep 0.1; done", marker.display());
    let out = home.output(&["run", "--kind", "e2e:term", "--max-time", "2s", "--", "sh", "-c", &script]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(124), "{err}");
    assert!(err.contains("rigsem: e2e:term hit the max run time 2s, stopped"), "{err}");
    assert!(!err.contains("cannot stop"), "{err}");
    assert_eq!(std::fs::read_to_string(&marker).unwrap_or_default().trim(), "cleaned", "{err}");
    assert_no_process("^sleep 4323$");
    // The tree was gone well within the 5 s grace period, so no SIGKILL round was needed.
    let one = home.json(&["history", "e2e:term", "--json"]);
    assert_eq!(one["runs"][0]["timed_out"], true, "{one}");
    let wall = one["runs"][0]["wall_ms"].as_u64().unwrap();
    assert!((2000..6000).contains(&wall), "wall {wall} ms: {one}");
}

#[test]
fn max_run_time_kills_a_tree_that_ignores_sigterm_after_the_grace_period() {
    let home = Home::new("maxtime-kill", "");
    let pidfile = home.dir.join("root.pid");
    // `trap '' TERM` is inherited, so the shell and every child ignore SIGTERM.
    let script = format!("trap '' TERM; echo $$ > \"{}\"; sleep 4324 & while :; do sleep 1; done", pidfile.display());
    let out = home.output(&["run", "--kind", "e2e:stubborn", "--max-time", "2s", "--", "sh", "-c", &script]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(124), "{err}");
    assert!(err.contains("rigsem: e2e:stubborn hit the max run time 2s, stopped"), "{err}");
    assert!(!err.contains("cannot stop"), "{err}");
    assert!(!pid_exists(&std::fs::read_to_string(&pidfile).unwrap()), "the root survived");
    assert_no_process("^sleep 4324$");
    // 2 s limit plus the full 5 s grace before SIGKILL.
    let one = home.json(&["history", "e2e:stubborn", "--json"]);
    let wall = one["runs"][0]["wall_ms"].as_u64().unwrap();
    assert!(wall >= 6900, "wall {wall} ms: {one}");
}

/// A run inside a job on a full machine: the inner run must not queue behind its own parent.
#[test]
fn nested_run_runs_inline_on_a_full_machine() {
    // 2 GiB usable RAM: the outer job holds 1.5 GiB, so a second reservation could never start.
    let home = Home::new(
        "nested",
        "[ram]
margin_percent = 0.0
total_override_mb = 2048
",
    );
    let rigsem = env!("CARGO_BIN_EXE_rigsem");
    let mut child = home
        .cmd(&[
            "run",
            "--kind",
            "e2e:outer",
            "--ram",
            "1536M",
            "--",
            rigsem,
            "run",
            "--kind",
            "e2e:inner",
            "--ram",
            "1536M",
            "--",
            "sh",
            "-c",
            "exit 7",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = Instant::now();
    while child.try_wait().unwrap().is_none() {
        if start.elapsed() > WAIT_LIMIT {
            let _ = child.kill();
            panic!("nested run did not finish: the inner job queued behind its parent");
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    let out = child.wait_with_output().unwrap();
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(7), "{err}");
    assert!(err.contains("rigsem: inside job e2e:outer, running inline under its reservation"), "{err}");
    assert!(!err.contains("queued"), "{err}");
    assert!(err.contains("rigsem: done e2e:outer in "), "{err}");

    let all = home.json(&["history", "--json"]);
    let kinds = all["kinds"].as_array().unwrap();
    assert!(kinds.iter().any(|k| k["kind"] == "e2e:outer" && k["runs"] == 1), "{all}");
    assert!(!kinds.iter().any(|k| k["kind"] == "e2e:inner"), "{all}");
}

/// A copied or made-up variable is not a parent job: the run reserves like any other.
#[test]
fn forged_job_variable_is_ignored() {
    let home = Home::new("forged", "");
    let out = home
        .cmd(&["run", "--kind", "e2e:forged", "--", "true"])
        .env("RIGSEM_JOB", format!("{}:1:1:e2e:fake", std::process::id()))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let err = text(&out.stderr);
    assert!(out.status.success(), "{err}");
    assert!(!err.contains("running inline"), "{err}");
    assert!(err.contains("rigsem: done e2e:forged in "), "{err}");
    let all = home.json(&["history", "--json"]);
    assert!(all["kinds"].as_array().unwrap().iter().any(|k| k["kind"] == "e2e:forged"), "{all}");
}

/// Ctrl+C reaches an inline nested job as it reaches a normal one: rigsem ignores SIGINT while it
/// waits, and that ignore must not survive into the nested program.
#[test]
fn ctrl_c_kills_an_inline_nested_job_with_default_handling() {
    let home = Home::new("nested-sigint", "");
    let rigsem = env!("CARGO_BIN_EXE_rigsem");
    let mut child = home.spawn_in_group(&[
        "run",
        "--kind",
        "e2e:outer",
        "--",
        rigsem,
        "run",
        "--",
        "sh",
        "-c",
        "echo ready; exec sleep 30",
    ]);
    wait_ready(&mut child);
    // SAFETY: signals the child's own process group: both rigsem processes and the job.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
    let (code, err) = finish(child);
    assert_eq!(code, Some(130), "{err}");
    assert!(err.contains("running inline"), "{err}");
    assert!(err.contains("rigsem: done e2e:outer") && err.contains("exit 130"), "{err}");
}

/// A nested run reparented away from its job (double fork) is not in the job's parent chain; a
/// valid `RIGSEM_JOB` still makes it run inline instead of queueing behind its own parent.
#[test]
fn reparented_nested_run_runs_inline() {
    let home = Home::new(
        "nested-reparented",
        "[ram]
margin_percent = 0.0
total_override_mb = 2048
",
    );
    let rigsem = env!("CARGO_BIN_EXE_rigsem");
    let marker = home.dir.join("inner-done");
    let marker = marker.to_str().unwrap();
    // The subshell exits at once, so the delayed inner run is orphaned before it starts. The
    // outer job waits for it at most 10 s; a queued inner run would only start after that.
    let script = format!(
        "( (sleep 0.5; exec '{rigsem}' run --kind e2e:inner --ram 1536M -- sh -c 'echo x > \"$0\"' '{marker}') & ); \
         i=0; while [ ! -f '{marker}' ] && [ $i -lt 100 ]; do sleep 0.1; i=$((i+1)); done; \
         [ -f '{marker}' ] && echo inner-ran-inside"
    );
    let out = home.output(&["run", "--kind", "e2e:outer", "--ram", "1536M", "--", "sh", "-c", &script]);
    let (stdout, err) = (text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(0), "{err}");
    assert!(stdout.contains("inner-ran-inside"), "{stdout}\n{err}");
    assert!(err.contains("rigsem: inside job e2e:outer, running inline under its reservation"), "{err}");
    assert!(!err.contains("queued"), "{err}");
}
