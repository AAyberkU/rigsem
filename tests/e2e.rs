//! End-to-end tests of the `rigsem` binary on Windows. Each test gets its own RIGSEM_HOME
//! (config + database) in the temp directory, so tests can run in parallel.
#![cfg(windows)]

use serde_json::{Value, json};
use std::io::Write;
use std::path::{Path, PathBuf};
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
    // A tiny request and no margin, so "would start" does not depend on how much RAM is free.
    let home = Home::new("plan", "[ram]\nmargin_percent = 0.0\n");
    let p = home.json(&["plan", "--json", "--ram", "64M", "--", "cargo", "build", "--release"]);
    assert_eq!(p["kind"], "cargo:build");
    assert_eq!(p["plan"]["source"], "declared");
    assert_eq!(p["plan"]["resources"]["ram_mb"], 64);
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

/// The shape agents and the hook use: Git Bash forks for the redirect, and the forked child runs
/// an sh script (like the pnpm, npm and npx shims) that runs a CPU-heavy native program. rigsem
/// 0.3.0 let Git Bash start the script outside the job (breakaway was allowed) and measured
/// only the idle root bash: about 10 MB and 0.0 cores. The work must now be measured, and
/// `--allow-breakaway` must still run the job. Skipped without Git Bash.
#[test]
fn git_bash_shim_with_redirect_is_measured() {
    let Some(bash) = git_bash() else {
        eprintln!("skipped: Git Bash not found");
        return;
    };
    let home = Home::new("gitbash-shim", "");
    let shim = home.dir.join("shim.sh");
    // powershell.exe is a native program on every Windows. A fixed amount of work (about 2 s of
    // CPU on a Ryzen 5 7500F), so a busy machine makes it slower, not lighter.
    std::fs::write(
        &shim,
        "#!/bin/sh\nexec powershell.exe -NoProfile -NonInteractive -Command \
         '$x = 0; for ($i = 0; $i -lt 1500000; $i++) { $x += $i }'\n",
    )
    .unwrap();
    let fwd = |p: &std::path::Path| p.display().to_string().replace('\\', "/");
    let script = format!(" {} > {} 2>&1", fwd(&shim), fwd(&home.dir.join("shim.log")));
    let bash = bash.to_string_lossy().into_owned();

    let out = home.output(&["run", "--kind", "e2e:shim", "--", &bash, "-c", &script]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let h = home.json(&["history", "e2e:shim", "--json"]);
    let r = &h["runs"][0];
    let cpu_ms = r["avg_cores"].as_f64().unwrap() * r["wall_ms"].as_f64().unwrap();
    // Escaped, rigsem measured only the idle bash: about 15-40 ms.
    assert!(cpu_ms >= 500.0, "{cpu_ms:.0} ms of CPU measured: {h}");
    assert!(r["peak_ram_mb"].as_u64().unwrap() >= 32, "{h}");
    assert_eq!(r["unmeasured"], false, "{h}");

    let out = home.output(&["run", "--kind", "e2e:shim-breakaway", "--allow-breakaway", "--", &bash, "-c", &script]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("rigsem: done e2e:shim-breakaway in "), "{}", text(&out.stderr));
}

/// PATH with the built rigsem.exe first, so a rewritten command finds `rigsem`.
fn path_with_rigsem() -> std::ffi::OsString {
    let exe_dir = PathBuf::from(env!("CARGO_BIN_EXE_rigsem")).parent().unwrap().to_path_buf();
    std::env::join_paths(
        std::iter::once(exe_dir).chain(std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())),
    )
    .unwrap()
}

/// The hook's PowerShell rewrite, run by Windows PowerShell 5.1 and (when installed) PowerShell 7
/// as the outer shell calling the real rigsem.exe: the outer quoting survives native-argument
/// passing, the script text (quotes, unicode) arrives intact, stderr stays readable text and
/// the native exit code comes back.
#[test]
fn hook_rewrite_runs_in_powershell() {
    let home = Home::new("powershell", "");
    let script = "$a = 'it''s \u{fc}\u{2014}\"q\"'; Write-Output \"[$($a.Length)]\" ([int][char]$a[5]) ([int][char]$a[6]); \
                  [Console]::Error.WriteLine('to-stderr'); Write-Error 'boom'; cargo build --rigsem-no-such-flag 2>$null; \
                  cmd /c \"echo nat-err 1>&2 & exit 7\"";
    let input = json!({ "session_id": "s'1", "permission_mode": "bypassPermissions", "tool_name": "PowerShell", "tool_input": { "command": script } })
        .to_string();
    let out = home.hook("pretooluse", &input);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    let wrapped = v["hookSpecificOutput"]["updatedInput"]["command"].as_str().unwrap().to_string();
    assert!(wrapped.starts_with("& rigsem run --kind 'cargo:build' --session 's''1' -- "), "{wrapped}");

    for shell in ["powershell.exe", "pwsh.exe"] {
        let run = match Command::new(shell)
            .args(["-NoProfile", "-NonInteractive", "-Command", &format!("{wrapped}; exit $LASTEXITCODE")])
            .env("PATH", path_with_rigsem())
            .env("RIGSEM_HOME", &home.dir)
            .stdin(Stdio::null())
            .output()
        {
            Ok(run) => run,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                eprintln!("skipped: {shell} not found");
                continue;
            }
            Err(e) => panic!("{shell}: {e}"),
        };
        let err = text(&run.stderr);
        assert_eq!(run.status.code(), Some(7), "{shell}: {err}");
        assert_eq!(text(&run.stdout).replace("\r\n", "\n"), "[10]\n252\n8212\n", "{shell}: {err}");
        for want in ["to-stderr", "boom", "nat-err", "rigsem: done cargo:build in "] {
            assert!(err.contains(want), "{shell}: missing {want:?} in {err}");
        }
        assert!(!err.contains("CLIXML"), "{shell}: {err}");
    }
}

/// A future plugin may call a hook subcommand this exe does not have; that must not block the
/// tool call (exit 2 would).
#[test]
fn hook_argument_errors_exit_0_silently() {
    let home = Home::new("hookargs", "");
    for args in [&["hook", "future-event"][..], &["hook", "pretooluse", "--bogus"], &["hook"]] {
        let out = home.output(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", text(&out.stderr));
        assert!(out.stdout.is_empty() && out.stderr.is_empty(), "{args:?}: {}", text(&out.stderr));
    }
    // Other commands still report usage errors.
    assert_eq!(home.output(&["no-such-command"]).status.code(), Some(2));
}

/// With no rigsem job running, the oldest job starts after `queue.idle_admit_s` even though
/// the machine has less free RAM than it reserved (here: far more RAM is pretended than exists).
#[test]
fn idle_rule_starts_a_job_held_back_by_outside_memory() {
    // idle_admit_s leaves room for a slow first poll on a busy machine: if the first admission
    // check came after the idle time, the job would start without the "queued" line.
    let home = Home::new("idle", "idle_admit_s = 4\n[ram]\ntotal_override_mb = 4000000\n");
    let out = home.output(&["run", "--kind", "e2e:idle", "--ram", "2000G", "--", "cmd", "/c", "exit", "4"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{err}");
    assert!(err.contains("rigsem: queued e2e:idle (position 1 of 1): RAM: needs 2000.0 GB, "), "{err}");
    assert!(err.contains("rigsem: started e2e:idle after "), "{err}");
    assert!(
        err.contains(" although only ") && err.contains(" GB RAM is free (memory held by programs outside rigsem)"),
        "{err}"
    );
}

/// Ctrl+C reaches the job and the job decides: a Python child that catches KeyboardInterrupt
/// sees it under rigsem exactly as without it, and rigsem exits with the child's code.
/// Skipped when no Python is on PATH.
#[test]
fn ctrl_c_reaches_the_job() {
    use std::os::windows::process::CommandExt;
    const CREATE_NEW_CONSOLE: u32 = 0x0000_0010;
    let python = ["python.exe", "python3.exe", "py.exe"].into_iter().find(|p| {
        Command::new(p).args(["-c", "pass"]).stdout(Stdio::null()).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
    });
    let Some(python) = python else {
        eprintln!("skipped: no Python on PATH");
        return;
    };
    // A clean baseline: this test process may have inherited "ignore Ctrl+C" from the shell
    // that started cargo, and children inherit it. Without it, Ctrl+C is delivered normally.
    // SAFETY: a null handler with `add = false` only clears the process-wide ignore flag.
    unsafe { windows::Win32::System::Console::SetConsoleCtrlHandler(None, false) }.unwrap();
    let home = Home::new("ctrlc", "");
    let child = home.dir.join("child.py");
    std::fs::write(
        &child,
        "import ctypes, sys, time\n\
         k = ctypes.windll.kernel32\n\
         time.sleep(0.5)\n\
         try:\n    k.GenerateConsoleCtrlEvent(0, 0)\n    time.sleep(5)\n    res, code = 'survived', 0\n\
         except KeyboardInterrupt:\n    res, code = 'interrupted', 5\n\
         open(sys.argv[1], 'w').write(res)\n\
         sys.exit(code)\n",
    )
    .unwrap();
    let rigsem = env!("CARGO_BIN_EXE_rigsem");
    // Direct, under rigsem, and inline in a nested run (rigsem inside a rigsem job).
    let results: Vec<(String, Option<i32>)> = [&[][..], &["run", "-q", "--"], &["run", "-q", "--", rigsem, "run", "--"]]
        .into_iter()
        .enumerate()
        .map(|(i, prefix)| {
            let result = home.dir.join(format!("result-{i}.txt"));
            let mut cmd = if prefix.is_empty() {
                Command::new(python)
            } else {
                let mut c = home.cmd(prefix);
                c.arg(python);
                c
            };
            let status = cmd.arg(&child).arg(&result).creation_flags(CREATE_NEW_CONSOLE).status().unwrap();
            (std::fs::read_to_string(&result).unwrap_or_default(), status.code())
        })
        .collect();
    assert_eq!(results[0], ("interrupted".to_string(), Some(5)), "direct run");
    assert_eq!(results[1], results[0], "under rigsem");
    assert_eq!(results[2], results[0], "nested run, inline");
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
            "cmd",
            "/c",
            "exit",
            "7",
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
        .cmd(&["run", "--kind", "e2e:forged", "--", "cmd", "/c", "exit", "0"])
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

/// A throwaway git repository with one empty commit and `counter.txt` ignored, so a job can
/// log its runs there without making the tree dirty. None when git is not installed.
fn clean_repo(name: &str) -> Option<PathBuf> {
    let nanos = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_nanos();
    let dir = std::env::temp_dir().join(format!("rigsem-e2e-repo-{name}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join(".gitignore"), "counter.txt\n").unwrap();
    let git = |args: &[&str]| {
        Command::new("git")
            .current_dir(&dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.com", "-c", "commit.gpgsign=false"])
            .args(args)
            .stdin(Stdio::null())
            .output()
            .ok()
            .is_some_and(|o| o.status.success())
    };
    (git(&["init", "-q"]) && git(&["add", ".gitignore"]) && git(&["commit", "-q", "-m", "init"])).then_some(dir)
}

/// `rigsem run <flags> -- cmd /c "<script>"` in `dir`, in the background. The script appends
/// a line to `counter.txt`, sleeps about 3 seconds and exits with 7.
fn spawn_counted(home: &Home, dir: &Path, flags: &[&str]) -> Child {
    let mut args = vec!["run"];
    args.extend_from_slice(flags);
    args.extend_from_slice(&["--", "cmd", "/c", "echo x>> counter.txt & ping -n 4 127.0.0.1 >nul & exit 7"]);
    home.cmd(&args).current_dir(dir).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::piped()).spawn().unwrap()
}

fn runs_counted(dir: &Path) -> usize {
    std::fs::read_to_string(dir.join("counter.txt")).map_or(0, |t| t.lines().count())
}

#[test]
fn dedupe_runs_an_identical_job_once() {
    let Some(repo) = clean_repo("dedupe") else {
        eprintln!("skipped: git is not available");
        return;
    };
    let home = Home::new("dedupe", "");
    let a = spawn_counted(&home, &repo, &["--dedupe", "--kind", "e2e:dd"]);
    home.wait_status("e2e:dd running", |s| kinds_in(s, "running").contains(&"e2e:dd".to_string()));
    let b = spawn_counted(&home, &repo, &["--dedupe", "--kind", "e2e:dd"]);
    let b = b.wait_with_output().unwrap();
    let a = a.wait_with_output().unwrap();

    assert_eq!(a.status.code(), Some(7), "{}", text(&a.stderr));
    assert_eq!(b.status.code(), Some(7), "{}", text(&b.stderr));
    assert_eq!(runs_counted(&repo), 1, "the job must run once");
    let err = text(&b.stderr);
    assert!(err.contains("rigsem: same job already running (pid "), "{err}");
    assert!(err.contains("), waiting for its result"), "{err}");
    assert!(err.contains("rigsem: same job finished (exit 7)"), "{err}");
    assert!(!err.contains("rigsem: done"), "the duplicate runs nothing: {err}");
    assert!(text(&a.stderr).contains("rigsem: done e2e:dd"), "{}", text(&a.stderr));
    eprintln!("duplicate stderr:\n{err}");
    let _ = std::fs::remove_dir_all(&repo);
}

/// A first run stopped by `--max-time` leaves 124 for its duplicates, written before its ticket
/// goes, so they neither hang nor run the job again.
#[test]
fn dedupe_duplicate_gets_the_max_time_exit_code() {
    let Some(repo) = clean_repo("dedupe-maxtime") else {
        eprintln!("skipped: git is not available");
        return;
    };
    let home = Home::new("dedupe-maxtime", "");
    let flags = ["--dedupe", "--max-time", "2", "--kind", "e2e:ddmt"];
    let a = spawn_counted(&home, &repo, &flags);
    home.wait_status("e2e:ddmt running", |s| kinds_in(s, "running").contains(&"e2e:ddmt".to_string()));
    let b = spawn_counted(&home, &repo, &flags);
    let (a, b) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
    assert_eq!(a.status.code(), Some(124), "{}", text(&a.stderr));
    assert_eq!(b.status.code(), Some(124), "{}", text(&b.stderr));
    assert!(text(&b.stderr).contains("rigsem: same job finished (exit 124)"), "{}", text(&b.stderr));
    assert_eq!(runs_counted(&repo), 1, "the job must run once");
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn without_dedupe_both_jobs_run() {
    let Some(repo) = clean_repo("nodedupe") else {
        eprintln!("skipped: git is not available");
        return;
    };
    let home = Home::new("nodedupe", "");
    let a = spawn_counted(&home, &repo, &["--kind", "e2e:nd"]);
    home.wait_status("e2e:nd running", |s| kinds_in(s, "running").contains(&"e2e:nd".to_string()));
    let b = spawn_counted(&home, &repo, &["--kind", "e2e:nd"]);
    let b = b.wait_with_output().unwrap();
    let a = a.wait_with_output().unwrap();
    assert_eq!((a.status.code(), b.status.code()), (Some(7), Some(7)));
    assert_eq!(runs_counted(&repo), 2, "without --dedupe every run starts");
    assert!(!text(&b.stderr).contains("same job"), "{}", text(&b.stderr));
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn dedupe_config_key_turns_it_on() {
    let Some(repo) = clean_repo("dedupe-cfg") else {
        eprintln!("skipped: git is not available");
        return;
    };
    let home = Home::new("dedupe-cfg", "dedupe = true\n");
    let a = spawn_counted(&home, &repo, &["--kind", "e2e:cfg"]);
    home.wait_status("e2e:cfg running", |s| kinds_in(s, "running").contains(&"e2e:cfg".to_string()));
    let b = spawn_counted(&home, &repo, &["--kind", "e2e:cfg"]);
    let (a, b) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
    assert_eq!((a.status.code(), b.status.code()), (Some(7), Some(7)));
    assert_eq!(runs_counted(&repo), 1);
    let _ = std::fs::remove_dir_all(&repo);
}

#[test]
fn dedupe_with_untracked_files_runs_normally() {
    let Some(repo) = clean_repo("dedupe-dirty") else {
        eprintln!("skipped: git is not available");
        return;
    };
    std::fs::write(repo.join("scratch.txt"), "work in progress").unwrap();
    let home = Home::new("dedupe-dirty", "");
    let a = spawn_counted(&home, &repo, &["--dedupe", "--kind", "e2e:dirty"]);
    home.wait_status("e2e:dirty running", |s| kinds_in(s, "running").contains(&"e2e:dirty".to_string()));
    let b = spawn_counted(&home, &repo, &["--dedupe", "--kind", "e2e:dirty"]);
    let (a, b) = (a.wait_with_output().unwrap(), b.wait_with_output().unwrap());
    assert_eq!((a.status.code(), b.status.code()), (Some(7), Some(7)));
    assert_eq!(runs_counted(&repo), 2, "a dirty tree is never shared");
    let err = text(&b.stderr);
    // The reason names the actual cause: an untracked file, not uncommitted changes.
    assert!(
        err.contains("rigsem: dedupe off, running normally: the working tree has untracked files (first: scratch.txt)"),
        "{err}"
    );
    assert!(!err.contains("same job"), "{err}");
    let _ = std::fs::remove_dir_all(&repo);
}

/// How many processes run `ping -n <marker> 127...` (the marker is unique to one test).
fn count_pings(marker: &str) -> usize {
    // `[x]` in the LIKE pattern keeps this query's own command line from matching itself.
    let (head, last) = marker.split_at(marker.len() - 1);
    let query = format!(
        "(Get-CimInstance Win32_Process -Filter \"CommandLine like '%ping -n {head}[{last}] 127%'\" | Measure-Object).Count"
    );
    let out = Command::new("powershell").args(["-NoProfile", "-NonInteractive", "-Command", &query]).output().unwrap();
    text(&out.stdout).trim().parse().unwrap_or_else(|_| panic!("count query failed: {}", text(&out.stderr)))
}

#[test]
fn max_run_time_stops_the_whole_tree_with_exit_124() {
    let home = Home::new("maxtime", "");
    let started = Instant::now();
    // cmd starts ping as a child: stopping the job must end both.
    let out = home.output(&[
        "run",
        "--kind",
        "e2e:hang",
        "--max-time",
        "2s",
        "--",
        "cmd",
        "/c",
        "ping",
        "-n",
        "4321",
        "127.0.0.1",
    ]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(124), "{err}");
    assert!(started.elapsed() < Duration::from_secs(30), "took {:?}", started.elapsed());
    assert!(err.contains("rigsem: e2e:hang hit the max run time 2s, stopped"), "{err}");
    assert!(err.contains("rigsem: stopped e2e:hang in "), "{err}");
    assert_eq!(count_pings("4321"), 0, "a ping outlived the stop");

    let one = home.json(&["history", "e2e:hang", "--json"]);
    assert_eq!(one["runs"][0]["timed_out"], true, "{one}");
    assert_eq!(one["runs"][0]["exit_code"], 124, "{one}");
    // The planner did not learn from the stopped run.
    assert_ne!(one["plan"]["source"], "history", "{one}");
    let line = text(&home.output(&["history", "e2e:hang"]).stdout);
    assert!(line.contains("exit 124") && line.contains("timed out"), "{line}");
}

#[test]
fn a_job_under_the_max_run_time_is_unaffected() {
    let home = Home::new("maxtime-ok", "");
    let out = home.output(&["run", "--kind", "e2e:quick", "--max-time", "30s", "--", "cmd", "/c", "echo fine& exit 3"]);
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(text(&out.stdout).trim(), "fine");
    assert!(!err.contains("max run time") && err.contains("rigsem: done e2e:quick"), "{err}");
    let one = home.json(&["history", "e2e:quick", "--json"]);
    assert_eq!(one["runs"][0]["timed_out"], false, "{one}");
}

#[test]
fn config_default_max_run_time_and_the_flag_override() {
    let home = Home::new("maxtime-cfg", "[defaults]\nmax_run_s = 1\n");
    let out = home.output(&["run", "--kind", "e2e:cfg", "--", "ping", "-n", "31", "127.0.0.1"]);
    assert_eq!(out.status.code(), Some(124), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("hit the max run time 1s, stopped"), "{}", text(&out.stderr));
    // `--max-time 0` lifts the configured limit for one job.
    let out = home.output(&["run", "--kind", "e2e:cfg", "--max-time", "0", "--", "ping", "-n", "3", "127.0.0.1"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
}

#[test]
fn the_max_run_time_starts_when_the_job_is_admitted() {
    // 2 GiB usable RAM: one 1.5 GiB job fits, two do not.
    let home = Home::new("maxtime-queue", "[ram]\nmargin_percent = 0.0\ntotal_override_mb = 2048\n");
    let mut a = home.spawn_sleep(&["--kind", "e2e:a", "--ram", "1536M"], 4);
    home.wait_status("e2e:a running", |s| kinds_in(s, "running").contains(&"e2e:a".to_string()));
    // B waits about 4 s in the queue, longer than its 2 s limit, then runs for 1 s.
    let b = home.spawn_sleep(&["--kind", "e2e:b", "--ram", "1536M", "--max-time", "2s"], 1);
    let b = b.wait_with_output().unwrap();
    assert_eq!(b.status.code(), Some(0), "{}", text(&b.stderr));
    assert!(!text(&b.stderr).contains("max run time"), "{}", text(&b.stderr));
    assert!(a.wait().unwrap().success());
}

/// A program for the runaway-limit tests: this test binary run with the filter `hog_helper`
/// plus `hog=<MiB>` and `secs=<n>` words (libtest takes the extra words as filters that match
/// nothing). Run as an ordinary test it does nothing. With `hog` it commits and touches that much
/// memory in 10 MiB steps, then idles for `secs` seconds (60 by default).
#[test]
fn hog_helper() {
    let arg = |key: &str| std::env::args().find_map(|a| a.strip_prefix(key).and_then(|n| n.parse::<u64>().ok()));
    let Some(mb) = arg("hog=") else { return };
    let chunks: Vec<Vec<u8>> = (0..mb / 10).map(|_| vec![1u8; 10 << 20]).collect();
    std::thread::sleep(Duration::from_secs(arg("secs=").unwrap_or(60)));
    drop(chunks);
}

fn hog_args(extra: &[&str], mb: u64, secs: u64) -> Vec<String> {
    let exe = std::env::current_exe().unwrap().to_string_lossy().into_owned();
    let mut args: Vec<String> = ["run"].into_iter().chain(extra.iter().copied()).map(String::from).collect();
    args.extend([
        "--".to_string(),
        exe,
        "--exact".to_string(),
        "hog_helper".to_string(),
        format!("hog={mb}"),
        format!("secs={secs}"),
    ]);
    args
}

#[test]
fn memory_limit_stops_a_runaway_job() {
    // Reserve 50 MiB, factor 1, floor 100 MiB: the ceiling is 100 MiB and the job wants 500.
    let home = Home::new("memlimit", "[windows]\nmemory_limit_factor = 1.0\nmemory_limit_min_mb = 100\n");
    let args = hog_args(&["--kind", "e2e:hog", "--ram", "50M"], 500, 60);
    let started = Instant::now();
    let out = home.output(&args.iter().map(String::as_str).collect::<Vec<_>>());
    let err = text(&out.stderr);
    assert!(started.elapsed() < Duration::from_secs(25), "stopped by the limit, not by the idle time: {err}");
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert!(
        err.contains(
            "rigsem: stopped e2e:hog: its processes reached the job memory limit of 0.1 GB \
             (windows.memory_limit_min_mb); raise windows.memory_limit_min_mb (0 turns it off)"
        ),
        "{err}"
    );
    eprintln!("{err}");

    // History marks the run, and the next plan does not learn from it.
    let one = home.json(&["history", "e2e:hog", "--json"]);
    assert_eq!(one["runs"][0]["limit_hit"], "memory", "{one}");
    assert_eq!(one["runs"][0]["exit_code"], 125, "{one}");
    assert_ne!(one["plan"]["source"], "history", "{one}");
    let text_history = text(&home.output(&["history", "e2e:hog"]).stdout);
    assert!(text_history.contains("exit 125") && text_history.contains("stopped (memory limit)"), "{text_history}");
}

#[test]
fn memory_limit_is_quiet_for_jobs_under_it_and_off_by_default() {
    // A job under its ceiling is left alone (200 MiB of 1000).
    let home = Home::new("memunder", "[windows]\nmemory_limit_factor = 1.0\nmemory_limit_min_mb = 1000\n");
    let args = hog_args(&["--kind", "e2e:under", "--ram", "50M"], 200, 1);
    let out = home.output(&args.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains("stopped"), "{}", text(&out.stderr));
    assert!(home.json(&["history", "e2e:under", "--json"])["runs"][0].get("limit_hit").is_none());

    // No limit configured: the same hog that the first test stops runs to its end.
    let home = Home::new("memoff", "");
    let args = hog_args(&["--kind", "e2e:off", "--ram", "50M"], 500, 1);
    let out = home.output(&args.iter().map(String::as_str).collect::<Vec<_>>());
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains("stopped"), "{}", text(&out.stderr));
}

#[test]
fn max_run_time_and_memory_limit_report_whichever_fired_first() {
    let cfg = "[windows]
memory_limit_factor = 1.0
memory_limit_min_mb = 100
";
    // The memory limit fires long before the 20 s maximum run time: exit 125, not timed out.
    let home = Home::new("both-mem", cfg);
    let args = hog_args(&["--kind", "e2e:hog", "--ram", "50M", "--max-time", "20s"], 500, 60);
    let out = home.output(&args.iter().map(String::as_str).collect::<Vec<_>>());
    let err = text(&out.stderr);
    assert_eq!(out.status.code(), Some(125), "{err}");
    assert!(err.contains("reached the job memory limit") && !err.contains("max run time"), "{err}");
    let one = home.json(&["history", "e2e:hog", "--json"]);
    assert_eq!((&one["runs"][0]["limit_hit"], &one["runs"][0]["timed_out"]), (&"memory".into(), &false.into()), "{one}");

    // A job under its memory ceiling that hangs: the maximum run time fires, exit 124.
    let home = Home::new("both-time", cfg);
    let args = hog_args(&["--kind", "e2e:idle", "--ram", "50M", "--max-time", "2s"], 20, 60);
    let started = Instant::now();
    let out = home.output(&args.iter().map(String::as_str).collect::<Vec<_>>());
    let err = text(&out.stderr);
    assert!(started.elapsed() < Duration::from_secs(25), "{err}");
    assert_eq!(out.status.code(), Some(124), "{err}");
    assert!(err.contains("hit the max run time 2s, stopped") && !err.contains("memory limit"), "{err}");
    let one = home.json(&["history", "e2e:idle", "--json"]);
    assert_eq!(one["runs"][0]["timed_out"], true, "{one}");
    assert!(one["runs"][0].get("limit_hit").is_none(), "{one}");
    let line = text(&home.output(&["history", "e2e:idle"]).stdout);
    assert!(line.contains("exit 124") && line.contains("timed out") && !line.contains("limit"), "{line}");
}

#[test]
fn process_limit_stops_a_job_that_starts_too_many_processes() {
    let home = Home::new("proclimit", "[windows]\nactive_process_limit = 4\n");
    // cmd.exe plus five pings of 20 s: the fifth process is one too many.
    let ping = "start /b ping -n 20 127.0.0.1 >nul";
    let script = format!("{ping} & {ping} & {ping} & {ping} & {ping}");
    let started = Instant::now();
    let out = home.output(&["run", "--quiet", "--kind", "e2e:bomb", "--", "cmd", "/c", &script]);
    let err = text(&out.stderr);
    assert!(started.elapsed() < Duration::from_secs(15), "{err}");
    assert_eq!(out.status.code(), Some(125), "{err}");
    // Also shown with --quiet.
    assert!(
        err.contains(
            "rigsem: stopped e2e:bomb: more than 4 processes were active in the job; \
             raise windows.active_process_limit (0 turns it off)"
        ),
        "{err}"
    );
    eprintln!("{err}");
    let one = home.json(&["history", "e2e:bomb", "--json"]);
    assert_eq!(one["runs"][0]["limit_hit"], "processes", "{one}");

    // The same job without the limit is untouched.
    let home = Home::new("procoff", "");
    let out =
        home.output(&["run", "--quiet", "--", "cmd", "/c", "start /b ping -n 2 127.0.0.1 >nul & ping -n 2 127.0.0.1 >nul"]);
    assert_eq!(out.status.code(), Some(0), "{}", text(&out.stderr));
    assert!(!text(&out.stderr).contains("stopped"), "{}", text(&out.stderr));
}

/// Background windows are on by default, so every job takes the CreateProcessW launch: output,
/// arguments, exit code, standard input and `RIGSEM_JOB` must be what the std launch gives.
#[test]
fn background_windows_keep_stdio_and_exit_code() {
    let home = Home::new("nofocus-stdio", "");
    for flag in [None, Some("--no-focus"), Some("--focus")] {
        let mut args = vec!["run"];
        args.extend(flag);
        // The flags are for the job, not for rigsem: after `--` they are just arguments.
        args.extend(["--", "cmd", "/c", "echo", "--no-focus", "--focus", "a  b", "q\"z", r"C:\my dir\"]);
        let out = home.output(&args);
        assert_eq!(out.status.code(), Some(0), "{flag:?}: {}", text(&out.stderr));
        assert_eq!(text(&out.stdout).trim(), r#"--no-focus --focus "a  b" q\"z "C:\my dir\\""#, "{flag:?}");
        assert!(text(&out.stderr).contains("rigsem: done echo in "), "{}", text(&out.stderr));

        let mut args = vec!["run", "--quiet"];
        args.extend(flag);
        args.extend(["--", "cmd", "/c", "exit", "3"]);
        assert_eq!(home.output(&args).status.code(), Some(3), "{flag:?}");

        // The job knows which job it is in (nested runs depend on it).
        let mut args = vec!["run", "--quiet"];
        args.extend(flag);
        args.extend(["--", "cmd", "/c", "echo", "%RIGSEM_JOB%"]);
        let out = home.output(&args);
        let job = text(&out.stdout).trim().to_string();
        assert!(!job.is_empty() && !job.contains('%'), "{flag:?}: RIGSEM_JOB = {job:?}");

        // Standard input reaches the job.
        let mut args = vec!["run"];
        args.extend(flag);
        args.extend(["--", "findstr", "x"]);
        let mut child = home.cmd(&args).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(b"one\r\nxray\r\n").unwrap();
        let out = child.wait_with_output().unwrap();
        assert_eq!(text(&out.stdout).trim(), "xray", "{flag:?}: {}", text(&out.stderr));
    }

    // A nested run inside a default job still runs inline.
    let exe = env!("CARGO_BIN_EXE_rigsem");
    let out = home.output(&["run", "--quiet", "--", "cmd", "/c", exe, "run", "--", "cmd", "/c", "exit", "6"]);
    assert_eq!(out.status.code(), Some(6), "{}", text(&out.stderr));
    assert!(text(&out.stderr).contains("running inline"), "{}", text(&out.stderr));

    // The config key turns it off, and a batch file runs either way (normal launch).
    let home = Home::new("nofocus-config", "[windows]\nbackground_windows = false\n");
    let out = home.output(&["run", "--", "cmd", "/c", "echo", "configured"]);
    assert_eq!(text(&out.stdout).trim(), "configured", "{}", text(&out.stderr));
    let script = home.dir.join("t.cmd");
    std::fs::write(&script, "@echo batch-ok %1\r\n").unwrap();
    for flag in ["--focus", "--no-focus"] {
        let out = home.output(&["run", flag, "--", script.to_str().unwrap(), "x y"]);
        assert_eq!(text(&out.stdout).trim(), "batch-ok \"x y\"", "{flag}: {}", text(&out.stderr));
    }
}

/// Opens one tiny WinForms window for a moment and reports whether it started minimised and
/// whether it became the foreground window. Needs an interactive desktop, and with `--focus`
/// the window may take focus for a moment, so it is not part of the default run:
/// `cargo test --test e2e -- --ignored no_focus_window`.
#[test]
#[ignore = "opens a short-lived window on the interactive desktop"]
fn no_focus_window_starts_minimised() {
    use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;
    let home = Home::new("nofocus-window", "");
    let script = home.dir.join("window.ps1");
    std::fs::write(
        &script,
        "Add-Type -AssemblyName System.Windows.Forms\r\n\
         Add-Type -Name W -Namespace T -MemberDefinition '[DllImport(\"user32.dll\")] public static extern bool IsIconic(System.IntPtr h); [DllImport(\"user32.dll\")] public static extern System.IntPtr GetForegroundWindow();'\r\n\
         $f = New-Object System.Windows.Forms.Form\r\n\
         $f.Text = 'rigsem-nofocus-test'\r\n\
         try {\r\n\
           $f.Show()\r\n\
           for ($i = 0; $i -lt 6; $i++) { [System.Windows.Forms.Application]::DoEvents(); Start-Sleep -Milliseconds 100 }\r\n\
           'ICONIC=' + [T.W]::IsIconic($f.Handle)\r\n\
           'FOREGROUND=' + ([T.W]::GetForegroundWindow() -eq $f.Handle)\r\n\
         } finally { $f.Close(); $f.Dispose() }\r\n",
    )
    .unwrap();
    let script = script.to_str().unwrap();
    let run = |flag: Option<&str>| {
        let before = unsafe { GetForegroundWindow() };
        let mut args = vec!["run", "--quiet"];
        args.extend(flag);
        args.extend(["--", "powershell", "-NoProfile", "-NonInteractive", "-ExecutionPolicy", "Bypass", "-File", script]);
        let out = home.output(&args);
        let after = unsafe { GetForegroundWindow() };
        (text(&out.stdout), text(&out.stderr), before == after)
    };
    // On by default; `--no-focus` is the same.
    for flag in [None, Some("--no-focus")] {
        let (stdout, stderr, same_foreground) = run(flag);
        assert!(stdout.contains("ICONIC=True"), "{flag:?} stdout: {stdout}\nstderr: {stderr}");
        assert!(stdout.contains("FOREGROUND=False"), "{flag:?} stdout: {stdout}\nstderr: {stderr}");
        assert!(same_foreground, "{flag:?}: the foreground window changed while the job ran");
    }

    // With `--focus` the window opens normally.
    let (stdout, stderr, _) = run(Some("--focus"));
    assert!(stdout.contains("ICONIC=False"), "stdout: {stdout}\nstderr: {stderr}");
}
