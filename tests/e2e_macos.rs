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
        let limit = v["vram"]["working_set_limit_mb"].as_u64().expect("GPU working set limit");
        assert!(limit >= 1024 && limit <= v["ram"]["total_mb"].as_u64().unwrap(), "{limit}");
    }
}

#[test]
#[cfg(target_arch = "aarch64")]
fn vram_request_above_the_gpu_limit_warns_and_still_runs() {
    let home = Home::new("vramlimit", "");
    let limit = home.json(&["status", "--json"])["vram"]["working_set_limit_mb"].as_u64().unwrap();
    let ask = format!("{}M", limit + 1024);
    let out = home.output(&["run", "--vram", &ask, "--", "true"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("GB VRAM, the GPU can use at most") && err.contains("iogpu.wired_limit_mb"), "{err}");
    let out = home.output(&["run", "--vram", "256M", "--", "true"]);
    assert!(!text(&out.stderr).contains("the GPU can use at most"), "{}", text(&out.stderr));
}

#[test]
fn doctor_reports_the_thermal_level_and_the_power_source() {
    let home = Home::new("doctor-power", "");
    // The exit code is 1 when any check fails (rigsem may not be on PATH in a test run); the JSON is complete.
    let v: Value = serde_json::from_slice(&home.output(&["doctor", "--json"]).stdout).unwrap();
    let detail = |name: &str| {
        let c = v["checks"].as_array().unwrap().iter().find(|c| c["name"] == name).unwrap_or_else(|| panic!("{name}: {v}"));
        assert_eq!(c["ok"], true, "{c}");
        c["detail"].as_str().unwrap().to_string()
    };
    assert!(detail("thermal").starts_with("thermal pressure "), "{v}");
    let power = detail("power");
    assert!(power.contains("Low Power Mode"), "{power}");
}

#[test]
fn status_json_has_power_readings_only_while_a_rule_is_on() {
    let off = Home::new("power-off", "");
    assert!(off.json(&["status", "--json"])["power"].is_null());
    let on = Home::new(
        "power-on",
        "[power]\ndefer_on_thermal = \"trapping\"\nmin_battery_percent = 1\ndefer_in_low_power_mode = true\n",
    );
    let p = &on.json(&["status", "--json"])["power"];
    assert!(p["thermal_level"].as_u64().unwrap() <= 4, "{p}");
    assert!(p["on_battery"].is_boolean(), "{p}");
    assert!(p["low_power_mode"].is_boolean(), "{p}");
}

#[test]
fn power_rule_holds_a_job_only_while_the_mac_is_in_that_state() {
    // Low Power Mode is usually off: then the job runs as without the rule. When it is on, the job
    // waits and says why. Either way the answer matches what `status` reads.
    let home = Home::new("power-lpm", "[power]\ndefer_in_low_power_mode = true\n");
    let lpm = home.json(&["status", "--json"])["power"]["low_power_mode"].as_bool().unwrap();
    let mut job = home.spawn_in_group(&["run", "--kind", "power", "--", "true"]);
    if lpm {
        std::thread::sleep(Duration::from_secs(2));
        assert!(job.try_wait().unwrap().is_none(), "the job must wait in Low Power Mode");
        let status = text(&home.output(&["status"]).stdout);
        assert!(status.contains("power: Low Power Mode is on"), "{status}");
        // SAFETY: the job's process group leader is this child.
        unsafe { libc::killpg(job.id() as i32, libc::SIGTERM) };
        let _ = job.wait();
    } else {
        let (code, err) = finish(job);
        assert_eq!(code, Some(0), "{err}");
        assert!(!err.contains("power:"), "{err}");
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

/// Base priority of a process (`proc_pidinfo(PROC_PIDTASKINFO)`, readable for any process of the
/// same user). A process in the system background band reports 4.
fn task_priority(pid: u32) -> i32 {
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let mut task = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    // SAFETY: the buffer is `size` bytes of writable memory.
    let got = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTASKINFO, 0, task.as_mut_ptr().cast(), size) };
    assert_eq!(got, size, "proc_pidinfo({pid}) failed");
    // SAFETY: proc_pidinfo filled the whole struct.
    unsafe { task.assume_init() }.pti_priority
}

fn children_of(pid: u32) -> Vec<u32> {
    let out = Command::new("ps").args(["-A", "-o", "pid=,ppid="]).output().unwrap();
    text(&out.stdout)
        .lines()
        .filter_map(|l| {
            let mut f = l.split_whitespace().map(|n| n.parse::<u32>().ok());
            Some((f.next()??, f.next()??))
        })
        .filter(|&(_, ppid)| ppid == pid)
        .map(|(p, _)| p)
        .collect()
}

/// Run a job that is a shell, which starts a shell, which runs `sleep` (job, child, grandchild)
/// and return the base priority of the three while they run.
fn job_tree_priorities(home: &Home, run_flags: &[&str]) -> [i32; 3] {
    let script = "sh -c 'echo ready; exec sleep 30'; exit 0";
    let mut args = vec!["run"];
    args.extend_from_slice(run_flags);
    args.extend_from_slice(&["--", "sh", "-c", script]);
    let mut child = home.spawn_in_group(&args);
    wait_ready(&mut child);
    let job = *children_of(child.id()).first().expect("the job process");
    let inner = *children_of(job).first().expect("the job's child");
    let prios = [job, inner, *children_of(inner).first().unwrap_or(&inner)].map(task_priority);
    // SAFETY: signals the child's own process group, which holds rigsem and the job.
    unsafe { libc::kill(-(child.id() as libc::pid_t), libc::SIGINT) };
    finish(child);
    prios
}

/// `--qos background` and `macos.qos = "background"` put the job and its descendants in the
/// background band (base priority 4); `--qos default` overrides the config. The negative checks
/// only mean something when this test itself does not run in the background band.
#[test]
fn background_qos_covers_the_whole_job_tree() {
    let own = task_priority(std::process::id());
    let off = Home::new("qos-off", "");
    let flag = job_tree_priorities(&off, &["--qos", "background"]);
    assert_eq!(flag, [4, 4, 4], "--qos background");
    let on = Home::new("qos-on", "[macos]\nqos = \"background\"\n");
    assert_eq!(job_tree_priorities(&on, &[]), [4, 4, 4], "macos.qos = background");
    if own > 4 {
        assert_eq!(job_tree_priorities(&off, &[]), [own; 3], "default");
        assert_eq!(job_tree_priorities(&on, &["--qos", "default"]), [own; 3], "--qos default over config");
    }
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
fn a_power_assertion_is_held_by_default_only_while_the_job_runs() {
    let home = Home::new("awake-default", "");
    let kind = format!("e2e-awake-{}", std::process::id());
    let mut child = home.spawn_in_group(&["run", "--kind", &kind, "--", "sleep", "4"]);
    let line = wait_assertion(&kind, true).expect("assertion not held while the job runs");
    assert!(line.contains("PreventUserIdleSystemSleep"), "{line}");
    assert!(!line.contains("PreventUserIdleDisplaySleep"), "{line}");
    let status = child.wait().unwrap();
    assert!(status.success());
    assert_eq!(awake_assertion(&kind), None, "assertion still held after the job ended");
}

#[test]
fn keep_awake_flag_wins_over_the_config_key_off() {
    let home = Home::new("awake-flag", "[macos]\nkeep_awake = false\n");
    let kind = format!("e2e-awake-flag-{}", std::process::id());
    let mut child = home.spawn_in_group(&["run", "--kind", &kind, "--keep-awake", "--", "sleep", "4"]);
    assert!(wait_assertion(&kind, true).is_some(), "assertion not held with --keep-awake");
    assert!(child.wait().unwrap().success());
    assert_eq!(awake_assertion(&kind), None);
}

#[test]
fn no_power_assertion_with_the_config_key_off() {
    let home = Home::new("awake-off", "[macos]\nkeep_awake = false\n");
    let kind = format!("e2e-awake-off-{}", std::process::id());
    let mut child = home.spawn_in_group(&["run", "--kind", &kind, "--", "sleep", "2"]);
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(awake_assertion(&kind), None, "an assertion is held with macos.keep_awake = false");
    assert!(child.wait().unwrap().success());
}

#[test]
fn no_keep_awake_flag_opts_one_job_out() {
    let home = Home::new("awake-no-flag", "");
    let kind = format!("e2e-awake-no-{}", std::process::id());
    let mut child = home.spawn_in_group(&["run", "--kind", &kind, "--no-keep-awake", "--", "sleep", "2"]);
    std::thread::sleep(Duration::from_millis(1200));
    assert_eq!(awake_assertion(&kind), None, "an assertion is held with --no-keep-awake");
    assert!(child.wait().unwrap().success());
}

#[test]
fn an_inline_nested_run_takes_no_assertion_of_its_own() {
    let home = Home::new("awake-nested", "");
    let outer = format!("e2e-awake-outer-{}", std::process::id());
    let inner = format!("e2e-awake-inner-{}", std::process::id());
    let rigsem = env!("CARGO_BIN_EXE_rigsem");
    let mut child =
        home.spawn_in_group(&["run", "--kind", &outer, "--", rigsem, "run", "--kind", &inner, "--", "sleep", "3"]);
    assert!(wait_assertion(&outer, true).is_some(), "the outer job holds no assertion");
    std::thread::sleep(Duration::from_millis(1000));
    assert_eq!(awake_assertion(&inner), None, "the inline nested run took its own assertion");
    assert!(child.wait().unwrap().success());
    assert_eq!(awake_assertion(&outer), None);
}

#[test]
fn doctor_reports_whether_power_assertions_can_be_created() {
    let home = Home::new("awake-doctor", "");
    let out = home.output(&["doctor", "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let text = v.to_string();
    assert!(text.contains("keep-awake"), "{text}");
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
