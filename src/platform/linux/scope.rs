//! Optional transient systemd user scope for a job (`linux.systemd_scope`).
//!
//! With the cpu cgroup controller on, nice only ranks a job against the processes in its own CPU
//! group (the slice or scope the agent runs in); the rest of the desktop sits in other groups and
//! gets no benefit. A scope of its own in `background.slice` with a low `CPUWeight` (and
//! `IOWeight`) lowers the job against everything in the user session.
//!
//! How: the child blocks between `fork` and `exec` on a pipe (the gate). A helper thread asks
//! the user manager over D-Bus (`busctl --user call ... StartTransientUnit`) for a scope that
//! contains the child's PID, waits until `/proc/<pid>/cgroup` shows the move and then opens the
//! gate. So the job's first instruction already runs in the scope and every process it starts
//! inherits it, while the job stays rigsem's own child in rigsem's process group: exit code,
//! Ctrl+C, tree sampling and `ProcId` work as without a scope. The child waits at most
//! `GATE_TIMEOUT` for the gate, then runs anyway.
//!
//! Only weights are set: no quota, no memory limit. The scope is not tied to rigsem (no
//! `AddRef`, no controller), so it lives as long as a process of the job does, then systemd
//! collects it (`CollectMode=inactive-or-failed`). Fail open: anything that goes wrong opens the
//! gate and the job runs with nice only.

use super::process::entry;
use super::read;
use crate::platform::ScopeWeights;
use std::ffi::OsString;
use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// The slice job scopes go to. systemd ships it with `CPUWeight=30` for low-priority user work;
/// it is a sibling of `app.slice` (apps, terminals, the agent) and `session.slice` (the desktop).
pub(super) const SLICE: &str = "background.slice";

/// How long the user manager may take to move the child before the job starts without it.
const MOVE_TIMEOUT: Duration = Duration::from_secs(2);

/// Hard cap on the child's wait at the gate, whatever busctl and D-Bus do. Covers busctl's own
/// 2 s call timeout plus `MOVE_TIMEOUT`, with room to start busctl.
const GATE_TIMEOUT: Duration = Duration::from_secs(5);

/// Per-cgroup files that cap a process. A job must not leave a cgroup that has one of these set
/// (the scope would take it out of the cap) nor enter a slice that has one. A non-empty
/// `cpuset.cpus` or `cpuset.mems` restricts the CPUs or memory nodes at that level and counts too.
/// `pids.max` is not among them: systemd gives every unit the manager's `DefaultTasksMax`, the
/// job's scope included.
const LIMIT_FILES: [&str; 7] =
    ["memory.max", "memory.high", "memory.swap.max", "cpu.max", "io.max", "cpuset.cpus", "cpuset.mems"];

/// `/proc/1/cgroup` of the host's systemd. The PID the child sends is the one in rigsem's PID
/// namespace, but the user manager reads it in the host's: in a private PID namespace that sees
/// the host's cgroups and session bus, the manager would move an unrelated process.
const HOST_INIT_CGROUP: &str = "0::/init.scope";

/// Why a scope cannot be used here; the job then gets nice only. These are facts about the
/// environment (no user manager, a limit on the way), so `rigsem run` falls back silently and
/// `rigsem doctor` names the reason.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Unavailable {
    pub reason: String,
}

/// Where the scope's user manager lives, when rigsem itself runs under it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Placement {
    pub busctl: PathBuf,
    /// rigsem's own unit (the last component of its cgroup path), for messages.
    pub own_unit: String,
}

/// Can a job be put into a scope from here? Checks that PID 1 is the host's systemd (no private
/// PID namespace), rigsem's cgroup (it must run under `user@<uid>.service`, the user manager's
/// tree; a login session's `session-N.scope` (SSH, a text console) is not), the absence of limits
/// on the way out and on `background.slice`, a session bus address and `busctl`. Cheap: no D-Bus
/// call.
pub(super) fn placement() -> Result<Placement, Unavailable> {
    let init = read("/proc/1/cgroup").unwrap_or_default();
    let cgroup = read("/proc/self/cgroup").unwrap_or_default();
    // SAFETY: getuid cannot fail.
    let uid = unsafe { libc::getuid() };
    placement_with(&init, &cgroup, uid, Path::new("/sys/fs/cgroup"), &|k| std::env::var_os(k), &|| {
        super::process::resolve_program("busctl")
    })
}

type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// cgroup v1 controllers whose binding to a v1 hierarchy takes them away from the unified one
/// (CPUWeight, IOWeight, memory and cpuset would then not apply), plus systemd's own v1 tree.
const V1_BLOCKING: [&str; 9] = ["name=systemd", "cpu", "cpuacct", "cpuset", "memory", "blkio", "io", "pids", "freezer"];

/// Is `init_cgroup` (the text of `/proc/1/cgroup`) the host's systemd on the unified hierarchy?
/// A v1 hierarchy that holds only other controllers (`net_cls`, `net_prio`, `perf_event`, mounted
/// by a VPN or a container tool) leaves systemd's v2 tree whole, so its line is allowed.
fn is_host_init(init_cgroup: &str) -> bool {
    let mut unified = false;
    for line in init_cgroup.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
        if line == HOST_INIT_CGROUP {
            unified = true;
            continue;
        }
        // "<id>:<controller,...>:<path>"; any other v2 line ("0::...") is not the host's init.
        let Some((_, rest)) = line.split_once(':') else { return false };
        let Some((controllers, _)) = rest.split_once(':') else { return false };
        if controllers.is_empty() || controllers.split(',').any(|c| V1_BLOCKING.contains(&c)) {
            return false;
        }
    }
    unified
}

fn placement_with(
    init_cgroup: &str,
    cgroup: &str,
    uid: u32,
    root: &Path,
    env: Env,
    busctl: &dyn Fn() -> Option<PathBuf>,
) -> Result<Placement, Unavailable> {
    let no = |reason: String| Err(Unavailable { reason });
    if !is_host_init(init_cgroup) {
        return no(format!(
            "PID 1 is not the host's systemd ({HOST_INIT_CGROUP}); rigsem may run in a PID namespace of its own"
        ));
    }
    let Some(path) = cgroup.lines().find_map(|l| l.strip_prefix("0::")).map(str::trim) else {
        return no("no cgroup v2".into());
    };
    let manager = format!("user@{uid}.service");
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    let Some(at) = parts.iter().position(|p| *p == manager) else {
        return no(format!("rigsem does not run under the systemd user manager ({manager}) but in {path}"));
    };
    let base: PathBuf = parts[..=at].iter().fold(root.to_path_buf(), |d, p| d.join(p));
    // From the manager's child down to rigsem's own cgroup: leaving any of them must not lift a limit.
    let mut dir = base.clone();
    for part in &parts[at + 1..] {
        dir.push(part);
        if let Some(file) = limit_in(&dir) {
            return no(format!("{part} has {file} set and a scope would take jobs out of it"));
        }
    }
    if let Some(file) = limit_in(&base.join(SLICE)) {
        return no(format!("{SLICE} has {file} set"));
    }
    let has = |k: &str| env(k).is_some_and(|v| !v.is_empty());
    let socket = env("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()).map(|d| PathBuf::from(d).join("bus"));
    if !has("DBUS_SESSION_BUS_ADDRESS") && !socket.is_some_and(|s| s.exists()) {
        return no("no session bus (DBUS_SESSION_BUS_ADDRESS and XDG_RUNTIME_DIR/bus are missing)".into());
    }
    let Some(busctl) = busctl() else { return no("busctl not found".into()) };
    let own_unit = parts.last().copied().unwrap_or(manager.as_str()).to_string();
    Ok(Placement { busctl, own_unit })
}

/// The first limit file in `dir` that is set (a missing or empty file or `max` is no limit).
fn limit_in(dir: &Path) -> Option<&'static str> {
    LIMIT_FILES.into_iter().find(|f| {
        read(dir.join(f)).is_some_and(|text| {
            let t = text.trim();
            match *f {
                // `max 100000`: quota, then period.
                "cpu.max" => t.split_whitespace().next().is_some_and(|q| q != "max"),
                // One line per device with a limit; empty when there is none.
                "io.max" => !t.is_empty(),
                // A CPU or memory node list; empty when this level restricts nothing.
                "cpuset.cpus" | "cpuset.mems" => !t.is_empty(),
                _ => !t.is_empty() && t != "max",
            }
        })
    })
}

/// The name of a job's scope: PID and start time, so a reused PID never collides.
pub(super) fn unit_name(pid: u32, start_time: u64) -> String {
    format!("rigsem-{pid}-{start_time}.scope")
}

/// `busctl` arguments for `StartTransientUnit(name, "fail", properties, [])`.
pub(super) fn busctl_args(name: &str, pid: u32, w: ScopeWeights, description: &str) -> Vec<String> {
    // Name, signature, then the value as busctl words (`au` takes a count and its items).
    let one = |key: &str, sig: &str, value: String| (key.to_string(), sig.to_string(), vec![value]);
    let mut props = vec![
        ("PIDs".to_string(), "au".to_string(), vec!["1".to_string(), pid.to_string()]),
        one("Slice", "s", SLICE.into()),
        one("CPUWeight", "t", w.cpu.to_string()),
    ];
    if w.io > 0 {
        props.push(one("IOWeight", "t", w.io.to_string()));
    }
    props.push(one("Description", "s", description.into()));
    props.push(one("CollectMode", "s", "inactive-or-failed".into()));
    let mut args: Vec<String> = [
        "--user",
        "--timeout=2",
        "--quiet",
        "call",
        "org.freedesktop.systemd1",
        "/org/freedesktop/systemd1",
        "org.freedesktop.systemd1.Manager",
        "StartTransientUnit",
        "ssa(sv)a(sa(sv))",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    args.extend([name.to_string(), "fail".into(), props.len().to_string()]);
    for (key, sig, words) in props {
        args.push(key);
        args.push(sig);
        args.extend(words);
    }
    args.push("0".into());
    args
}

/// Ask the user manager for the scope and wait until the child is in it. Returns the unit name.
fn place(pid: u32, w: ScopeWeights, p: &Placement, description: &str) -> Result<String, String> {
    let start = entry(pid).map(|e| e.start_time).ok_or("the job exited before it could be moved")?;
    let name = unit_name(pid, start);
    let out = Command::new(&p.busctl)
        .args(busctl_args(&name, pid, w, description))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .output()
        .map_err(|e| format!("cannot run busctl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(format!("busctl: {}", err.lines().next().unwrap_or("failed").trim()));
    }
    // The start job runs right after the call returns; the move is visible in /proc.
    let suffix = format!("/{name}");
    let deadline = Instant::now() + MOVE_TIMEOUT;
    while Instant::now() < deadline {
        if read(format!("/proc/{pid}/cgroup")).is_some_and(|t| t.lines().any(|l| l.trim_end().ends_with(&suffix))) {
            return Ok(name);
        }
        std::thread::sleep(Duration::from_millis(2));
    }
    Err(format!("{name} did not take the job within {} s", MOVE_TIMEOUT.as_secs()))
}

/// The fork/exec gate. Create it before `Command::spawn`, run `child_side` in `pre_exec`, and
/// call `finish` after `spawn` returned (successfully or not).
pub(super) struct Gate {
    /// Child's ends, as raw numbers for `pre_exec` (no allocation there).
    pub child: ChildFds,
    /// Parent's copies of the child's ends; closed after spawn so the helper sees EOF if no child.
    parent_pid_w: OwnedFd,
    parent_go_r: OwnedFd,
    helper: JoinHandle<Result<String, String>>,
    /// The child stops waiting by then at the latest (the gate is made before the fork).
    deadline: Instant,
}

/// File descriptors the child uses between fork and exec. All are close-on-exec.
#[derive(Debug, Clone, Copy)]
pub(super) struct ChildFds {
    pid_w: RawFd,
    go_r: RawFd,
    /// The helper's ends, which the child closes so a dead helper means EOF on `go_r`.
    pid_r: RawFd,
    go_w: RawFd,
}

fn pipe() -> std::io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0 as libc::c_int; 2];
    // SAFETY: `fds` is a valid two-element buffer.
    if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: pipe2 returned two fresh descriptors that nothing else owns.
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

impl Gate {
    pub fn new(w: ScopeWeights, p: Placement, description: String) -> std::io::Result<Gate> {
        let deadline = Instant::now() + GATE_TIMEOUT;
        let (pid_r, pid_w) = pipe()?;
        let (go_r, go_w) = pipe()?;
        let child =
            ChildFds { pid_w: pid_w.as_raw_fd(), go_r: go_r.as_raw_fd(), pid_r: pid_r.as_raw_fd(), go_w: go_w.as_raw_fd() };
        let helper = std::thread::Builder::new().name("rigsem-scope".into()).spawn(move || {
            let mut pid_r = File::from(pid_r);
            let mut go_w = File::from(go_w);
            let mut buf = [0u8; 4];
            // EOF: no child was forked (spawn failed); nothing to do.
            pid_r.read_exact(&mut buf).map_err(|_| String::new())?;
            let result = place(u32::from_ne_bytes(buf), w, &p, &description);
            // Open the gate whatever happened; a closed pipe opens it too.
            let _ = go_w.write_all(&[1]);
            result
        })?;
        Ok(Gate { child, parent_pid_w: pid_w, parent_go_r: go_r, helper, deadline })
    }

    /// The scope's unit name, or why the job runs without one (empty when no child started).
    /// Never waits past the gate's deadline: a helper still in busctl then is left to end on its
    /// own (detached), and the job counts as running without a scope.
    pub fn finish(self) -> Result<String, String> {
        drop(self.parent_pid_w);
        drop(self.parent_go_r);
        // The helper opens the gate just before it returns; give it until the deadline.
        while !self.helper.is_finished() && Instant::now() < self.deadline {
            std::thread::sleep(Duration::from_millis(1));
        }
        if !self.helper.is_finished() {
            return Err(format!("the systemd user manager did not answer within {} s", GATE_TIMEOUT.as_secs()));
        }
        self.helper.join().unwrap_or_else(|_| Err("scope helper failed".into()))
    }
}

/// `CLOCK_MONOTONIC` in milliseconds; async-signal-safe (0 if the clock cannot be read).
fn monotonic_ms() -> u64 {
    // SAFETY: a zeroed timespec is a valid out-value for clock_gettime.
    let mut t: libc::timespec = unsafe { std::mem::zeroed() };
    // SAFETY: `t` is valid for the call.
    unsafe { libc::clock_gettime(libc::CLOCK_MONOTONIC, &mut t) };
    t.tv_sec.max(0) as u64 * 1000 + t.tv_nsec.max(0) as u64 / 1_000_000
}

impl ChildFds {
    /// Between fork and exec: report our PID, then wait until the helper opens the gate (one
    /// byte or EOF), at most `GATE_TIMEOUT`. Only async-signal-safe calls, no allocation.
    pub fn child_side(&self) {
        // SAFETY: plain syscalls on descriptors inherited from the parent; buffers are on the stack.
        unsafe {
            libc::close(self.pid_r);
            libc::close(self.go_w);
            let pid = (libc::getpid() as u32).to_ne_bytes();
            if libc::write(self.pid_w, pid.as_ptr().cast(), pid.len()) == pid.len() as isize {
                let deadline = monotonic_ms() + GATE_TIMEOUT.as_millis() as u64;
                loop {
                    let left = deadline.saturating_sub(monotonic_ms()).min(libc::c_int::MAX as u64) as libc::c_int;
                    let mut fd = libc::pollfd { fd: self.go_r, events: libc::POLLIN, revents: 0 };
                    // Readable (the byte or EOF): the gate is open. 0: the deadline passed. Either
                    // way go on; only a signal (EINTR) waits again for the time that is left.
                    // last_os_error only reads errno, as std's own code between fork and exec does.
                    if libc::poll(&mut fd, 1, left) >= 0
                        || std::io::Error::last_os_error().raw_os_error() != Some(libc::EINTR)
                    {
                        break;
                    }
                }
            }
            libc::close(self.pid_w);
            libc::close(self.go_r);
        }
    }
}

/// Does the user manager answer? One D-Bus round trip, for `rigsem doctor`: its version.
pub(super) fn manager_version(p: &Placement) -> Result<String, String> {
    let out = Command::new(&p.busctl)
        .args([
            "--user",
            "--timeout=2",
            "get-property",
            "org.freedesktop.systemd1",
            "/org/freedesktop/systemd1",
            "org.freedesktop.systemd1.Manager",
            "Version",
        ])
        .stdin(Stdio::null())
        .output()
        .map_err(|e| format!("cannot run busctl: {e}"))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        return Err(err.lines().next().unwrap_or("busctl failed").trim().to_string());
    }
    // `s "262.2-1-arch"`
    let text = String::from_utf8_lossy(&out.stdout);
    Ok(text.trim().trim_start_matches("s ").trim_matches('"').to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Tree(PathBuf);

    impl Tree {
        fn new(name: &str) -> Tree {
            let dir = std::env::temp_dir().join(format!("rigsem-scope-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            Tree(dir)
        }

        fn file(&self, rel: &str, text: &str) {
            let p = self.0.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, text).unwrap();
        }
    }

    impl Drop for Tree {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    const APP: &str = "user.slice/user-1000.slice/user@1000.service/app.slice/app-term.scope";

    fn bus(k: &str) -> Option<OsString> {
        (k == "DBUS_SESSION_BUS_ADDRESS").then(|| "unix:path=/run/user/1000/bus".into())
    }

    fn found() -> Option<PathBuf> {
        Some("/usr/bin/busctl".into())
    }

    const INIT: &str = "0::/init.scope\n";

    fn check(t: &Tree, cgroup: &str, env: Env) -> Result<Placement, Unavailable> {
        placement_with(INIT, cgroup, 1000, &t.0, env, &found)
    }

    #[test]
    fn a_desktop_app_scope_is_usable() {
        let t = Tree::new("ok");
        t.file(&format!("{APP}/memory.max"), "max\n");
        t.file(&format!("{APP}/cpu.max"), "max 100000\n");
        t.file(&format!("{APP}/io.max"), "");
        t.file(&format!("{APP}/cpuset.cpus"), "\n");
        t.file(&format!("{APP}/cpuset.mems"), "");
        t.file("user.slice/user-1000.slice/user@1000.service/background.slice/memory.high", "max\n");
        // A cpuset on the user manager itself stays in force for background.slice below it.
        t.file("user.slice/user-1000.slice/user@1000.service/cpuset.cpus", "0-3\n");
        let p = check(&t, &format!("0::/{APP}\n"), &bus).unwrap();
        assert_eq!(p.own_unit, "app-term.scope");
    }

    #[test]
    fn limits_and_missing_pieces_fall_back() {
        let t = Tree::new("limits");
        let cg = format!("0::/{APP}\n");
        t.file(&format!("{APP}/memory.max"), "4294967296\n");
        let e = check(&t, &cg, &bus).unwrap_err();
        assert!(e.reason.contains("app-term.scope has memory.max"), "{e:?}");
        t.file(&format!("{APP}/memory.max"), "max\n");
        t.file("user.slice/user-1000.slice/user@1000.service/app.slice/cpu.max", "200000 100000\n");
        assert!(check(&t, &cg, &bus).unwrap_err().reason.contains("app.slice has cpu.max"));
        t.file("user.slice/user-1000.slice/user@1000.service/app.slice/cpu.max", "max 100000\n");
        t.file("user.slice/user-1000.slice/user@1000.service/background.slice/memory.high", "8589934592\n");
        assert!(check(&t, &cg, &bus).unwrap_err().reason.contains("background.slice has memory.high"));
        t.file("user.slice/user-1000.slice/user@1000.service/background.slice/memory.high", "max\n");
        // A cpuset on the way out or on background.slice: the job must keep its CPUs and nodes.
        t.file(&format!("{APP}/cpuset.cpus"), "0-3\n");
        assert!(check(&t, &cg, &bus).unwrap_err().reason.contains("app-term.scope has cpuset.cpus"));
        t.file(&format!("{APP}/cpuset.cpus"), "");
        t.file("user.slice/user-1000.slice/user@1000.service/app.slice/cpuset.mems", "0\n");
        assert!(check(&t, &cg, &bus).unwrap_err().reason.contains("app.slice has cpuset.mems"));
        t.file("user.slice/user-1000.slice/user@1000.service/app.slice/cpuset.mems", "\n");
        t.file("user.slice/user-1000.slice/user@1000.service/background.slice/cpuset.cpus", "4-7\n");
        assert!(check(&t, &cg, &bus).unwrap_err().reason.contains("background.slice has cpuset.cpus"));
        t.file("user.slice/user-1000.slice/user@1000.service/background.slice/cpuset.cpus", "");
        assert!(check(&t, &cg, &bus).is_ok());
        // Every unit gets the manager's DefaultTasksMax; that is no reason to stay.
        t.file(&format!("{APP}/pids.max"), "18015\n");
        assert!(check(&t, &cg, &bus).is_ok());
        // SSH or a text console: a login session scope, outside the user manager.
        let ssh = "0::/user.slice/user-1000.slice/session-3.scope\n";
        assert!(check(&t, ssh, &bus).unwrap_err().reason.contains("user@1000.service"));
        // A container with its own cgroup namespace, cgroup v1 only, another user's manager.
        assert!(check(&t, "0::/\n", &bus).is_err());
        assert!(check(&t, "1:name=systemd:/\n", &bus).unwrap_err().reason.contains("cgroup v2"));
        assert!(placement_with(INIT, &cg, 1001, &t.0, &bus, &found).is_err());
        // No session bus, or no busctl.
        let none = |_: &str| None;
        assert!(check(&t, &cg, &none).unwrap_err().reason.contains("no session bus"));
        let runtime_only = |k: &str| (k == "XDG_RUNTIME_DIR").then(|| t.0.clone().into_os_string());
        assert!(check(&t, &cg, &runtime_only).is_err());
        t.file("bus", "");
        assert!(check(&t, &cg, &runtime_only).is_ok());
        assert!(placement_with(INIT, &cg, 1000, &t.0, &bus, &|| None).unwrap_err().reason.contains("busctl"));
    }

    #[test]
    fn only_the_hosts_pid_1_allows_a_scope() {
        assert!(is_host_init("0::/init.scope\n"));
        assert!(is_host_init("0::/init.scope"));
        // A unified host where something mounted a v1 net_cls hierarchy (seen on CachyOS).
        assert!(is_host_init("1:net_cls:/\n0::/init.scope\n"));
        assert!(is_host_init("2:net_cls,net_prio:/\n1:perf_event:/\n0::/init.scope\n"));
        // The init of a container or sandbox (own PID namespace, host cgroup namespace), a cgroup
        // namespace root or another init, a hybrid v1/v2 host, a subgroup, an unreadable file (hidepid).
        for init in [
            "0::/system.slice/docker-0123abcd.scope\n",
            "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-box.scope\n",
            "0::/\n",
            "12:cpuset:/\n1:name=systemd:/init.scope\n0::/init.scope\n",
            "0::/init.scope/sub\n",
            "",
            "1:net_cls:/\n",
            "1:net_cls:/\n0::/\n",
            "3:cpu,cpuacct:/\n0::/init.scope\n",
            "2:memory:/\n1:net_cls:/\n0::/init.scope\n",
            "garbage\n0::/init.scope\n",
        ] {
            assert!(!is_host_init(init), "{init:?}");
        }
        let t = Tree::new("pidns");
        let cg = format!("0::/{APP}\n");
        let e = placement_with("0::/system.slice/docker-0123abcd.scope\n", &cg, 1000, &t.0, &bus, &found).unwrap_err();
        assert!(e.reason.contains("PID namespace"), "{e:?}");
        assert!(placement_with(INIT, &cg, 1000, &t.0, &bus, &found).is_ok());
    }

    #[test]
    fn busctl_call_carries_only_weights() {
        let args = busctl_args("rigsem-5-9.scope", 5, ScopeWeights { cpu: 10, io: 20 }, "rigsem job: cargo");
        let tail: Vec<&str> = args.iter().skip(9).map(String::as_str).collect();
        assert_eq!(
            tail,
            [
                "rigsem-5-9.scope",
                "fail",
                "6",
                "PIDs",
                "au",
                "1",
                "5",
                "Slice",
                "s",
                "background.slice",
                "CPUWeight",
                "t",
                "10",
                "IOWeight",
                "t",
                "20",
                "Description",
                "s",
                "rigsem job: cargo",
                "CollectMode",
                "s",
                "inactive-or-failed",
                "0"
            ]
        );
        let no_io = busctl_args("x.scope", 5, ScopeWeights { cpu: 10, io: 0 }, "d");
        assert!(!no_io.iter().any(|a| a == "IOWeight"));
        for banned in ["CPUQuota", "MemoryMax", "MemoryHigh", "TasksMax", "AddRef", "KillMode"] {
            assert!(!args.iter().any(|a| a.contains(banned)), "{banned}");
        }
        assert_eq!(unit_name(42, 777), "rigsem-42-777.scope");
    }
}
