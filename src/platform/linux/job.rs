//! A job: one child process tree with soft background priorities.
//!
//! Linux has no job objects, and rigsem does not move the job into a cgroup of its own, so the
//! tree is found by parent PID in /proc on every sample. Descendants that were seen once stay
//! tracked after they are reparented. Priorities are set in the child between `fork` and `exec`
//! and are inherited by everything it starts:
//! - CPU: nice +10 (`setpriority`), the Below Normal equivalent.
//! - Disk: I/O class best-effort, lowest level 7 (`ioprio_set`), which still gets disk time
//!   under load (the idle class could starve).
//! - Affinity: with `cpu.reserve_threads`, the highest-numbered allowed CPUs are left out
//!   (`sched_setaffinity`), as on Windows. Programs may widen it again; that is fine.
//! - systemd scope: with `linux.systemd_scope`, the child waits between `fork` and `exec` until
//!   the user manager has moved it into a scope of its own with low weights (see `scope`).
//!
//! The child stays in rigsem's process group, so a Ctrl+C at the terminal reaches it directly.
//! Nothing here kills, suspends or caps the job, except `kill_tree` at its maximum run time
//! (`rigsem run --max-time`), which signals the root, its descendants and the earlier members
//! still alive.

use super::gpu::{self, Tracker};
use super::process::{ProcessEntry, child_should_reset_sigint, entries, entry, memory_bytes};
use super::scope::{self, Gate};
use crate::platform::{LaunchOptions, stop};
use crate::types::{JobSample, ProcId};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

/// nice value of a background job (Windows Below Normal).
pub(super) const BACKGROUND_NICE: libc::c_int = 10;

/// From `<linux/ioprio.h>`.
const IOPRIO_WHO_PROCESS: libc::c_int = 1;
const IOPRIO_CLASS_SHIFT: libc::c_int = 13;
const IOPRIO_CLASS_BE: libc::c_int = 2;
const IOPRIO_CLASS_IDLE: libc::c_int = 3;
/// Best-effort class, lowest level.
pub(super) const BACKGROUND_IOPRIO: libc::c_int = (IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT) | 7;

/// How often `wait_timeout` checks whether the child has exited.
const POLL: Duration = Duration::from_millis(20);

/// A process that was a member at some sample.
#[derive(Debug, Clone, Copy)]
struct Seen {
    /// Own CPU time plus that of the children it reaped, ns (last value seen).
    cpu_ns: u64,
    ppid: u32,
    /// No longer in /proc.
    gone: bool,
    /// Gone and reaped by a tracked parent, whose children time now holds this CPU time.
    folded: bool,
}

pub struct Job {
    root: ProcId,
    exit_code: Option<i32>,
    /// CPU time of the root and every child it waited for, from `wait4` when it was reaped, ns.
    root_cpu_ns: u64,
    tracked: HashMap<ProcId, Seen>,
    peak_memory: u64,
    gpu: Option<Tracker>,
    /// The systemd scope the job runs in, when it got one.
    #[cfg_attr(not(test), allow(dead_code))]
    scope: Option<String>,
}

impl Job {
    /// Start `program args` with inherited stdio, cwd and environment, applying `opts`.
    pub fn spawn(program: &Path, args: &[OsString], opts: &LaunchOptions) -> Result<Job> {
        let (nice, low_io, reset_sigint) = (opts.below_normal, opts.low_io_priority, child_should_reset_sigint());
        // Raising the nice value is always allowed, lowering it is not: never go below our own.
        let target_nice = own_nice().max(BACKGROUND_NICE);
        let target_io = background_ioprio(own_ioprio());
        let affinity = (opts.reserve_threads > 0).then(|| reserved_affinity(opts.reserve_threads)).flatten();
        // No user manager (server, container, SSH, WSL) or a limit on the way: silently nice only.
        let gate = opts.systemd_scope.and_then(|w| {
            let placement = scope::placement().ok()?;
            let name = program.file_name().unwrap_or(program.as_os_str()).to_string_lossy();
            Gate::new(w, placement, format!("rigsem job: {name}"))
                .map_err(|e| eprintln!("rigsem: warning: no systemd scope ({e}); the job runs with nice only"))
                .ok()
        });
        let gate_fds = gate.as_ref().map(|g| g.child);
        let mut cmd = Command::new(program);
        cmd.args(args).envs(opts.env.iter().map(|(k, v)| (k, v)));
        // SAFETY: the closure runs between fork and exec and only makes plain syscalls (signal,
        // setpriority, ioprio_set, sched_setaffinity, and the gate's write, read and close) on
        // data prepared before the fork; it allocates nothing. Failures are ignored on purpose: a
        // job without a lowered priority still runs (fail open).
        unsafe {
            cmd.pre_exec(move || {
                if reset_sigint {
                    // rigsem ignores Ctrl+C while it waits; an ignored signal would survive exec.
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                }
                if nice {
                    libc::setpriority(libc::PRIO_PROCESS, 0, target_nice);
                }
                if low_io {
                    libc::syscall(libc::SYS_ioprio_set, IOPRIO_WHO_PROCESS, 0, target_io);
                }
                if let Some(set) = &affinity {
                    libc::sched_setaffinity(0, size_of::<libc::cpu_set_t>(), set);
                }
                if let Some(fds) = &gate_fds {
                    fds.child_side();
                }
                Ok(())
            });
        }
        reset_ignored_sigchld();
        let spawned = cmd.spawn();
        // A child that already exited (Ctrl+C at the gate, or a very short job) needs no warning.
        let running = spawned.as_ref().is_ok_and(|c| entry(c.id()).is_some_and(|e| !e.zombie));
        let scope = match gate.map(Gate::finish) {
            Some(Ok(name)) => Some(name),
            Some(Err(why)) if running && !why.is_empty() => {
                eprintln!("rigsem: warning: no systemd scope ({why}); the job runs with nice only");
                None
            }
            _ => None,
        };
        let child = spawned.with_context(|| format!("cannot start {}", program.display()))?;
        // Dropping the handle neither waits nor kills; the exit status is read with `wait4`.
        let pid = child.id();
        if nice && !priority_applied(pid, target_nice) {
            eprintln!("rigsem: warning: could not lower the job's priority; it runs at normal priority");
        }
        let root = ProcId { pid, start_time: entry(pid).map_or(0, |e| e.start_time) };
        Ok(Job {
            root,
            exit_code: None,
            root_cpu_ns: 0,
            tracked: HashMap::new(),
            peak_memory: 0,
            gpu: gpu::selected().map(Tracker::for_job),
            scope,
        })
    }

    pub fn root(&self) -> ProcId {
        self.root
    }

    /// The systemd scope the job runs in, if any.
    #[cfg(test)]
    pub(super) fn scope(&self) -> Option<&str> {
        self.scope.as_deref()
    }

    /// Wait up to `timeout` for the root process to exit; Some(exit code) when it has.
    pub fn wait_timeout(&mut self, timeout: Duration) -> Result<Option<i32>> {
        if self.exit_code.is_some() {
            return Ok(self.exit_code);
        }
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(code) = self.reap()? {
                return Ok(Some(code));
            }
            let now = Instant::now();
            if now >= deadline {
                return Ok(None);
            }
            std::thread::sleep(POLL.min(deadline - now));
        }
    }

    /// Stop the whole tree at the job's maximum run time: SIGTERM to the root, its descendants
    /// found now and every earlier member still alive (also after it was reparented), up to
    /// `stop::GRACE` for them to exit, then SIGKILL to whatever is left (see `stop`). Every
    /// process signalled once stays a victim, so a TERM-ignoring child whose parent exited is
    /// still killed. A process that detached before any scan saw it is not found.
    pub fn kill_tree(&mut self) -> Result<()> {
        stop::stop_tree(stop::GRACE, |known| self.live_tree(&entries(), known), stop::send)
    }

    /// The root, every earlier member and every process in `known` that is still alive, and all
    /// their live descendants, without zombies (nothing to signal).
    fn live_tree(&self, all: &[ProcessEntry], known: &HashSet<ProcId>) -> HashSet<ProcId> {
        let by_pid: HashMap<u32, &ProcessEntry> = all.iter().map(|e| (e.pid, e)).collect();
        let mut members: HashSet<ProcId> = HashSet::new();
        if self.exit_code.is_none()
            && by_pid.get(&self.root.pid).is_some_and(|e| self.root.start_time == 0 || e.id() == self.root)
        {
            members.insert(by_pid[&self.root.pid].id());
        }
        let alive = |id: &&ProcId| by_pid.get(&id.pid).is_some_and(|e| e.id() == **id);
        members.extend(self.tracked.keys().chain(known).filter(alive).copied());
        loop {
            let pids: HashSet<u32> = members.iter().map(|m| m.pid).collect();
            let new: Vec<ProcId> =
                all.iter().filter(|e| pids.contains(&e.ppid) && !pids.contains(&e.pid)).map(|e| e.id()).collect();
            if new.is_empty() {
                break;
            }
            members.extend(new);
        }
        members.retain(|id| !by_pid[&id.pid].zombie);
        members
    }

    /// Non-blocking `wait4`: the exit code, and the CPU time of the root and its waited-for children.
    fn reap(&mut self) -> Result<Option<i32>> {
        let mut status: libc::c_int = 0;
        // SAFETY: zeroed rusage is a valid out-value.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        let pid = self.root.pid as libc::pid_t;
        let rc = loop {
            // SAFETY: both pointers are valid for the call.
            let rc = unsafe { libc::wait4(pid, &mut status, libc::WNOHANG, &mut ru) };
            if rc == -1 && std::io::Error::last_os_error().kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break rc;
        };
        if rc == 0 {
            return Ok(None);
        }
        if rc < 0 {
            return Err(std::io::Error::last_os_error()).context("cannot wait for the job");
        }
        let micros = |t: libc::timeval| t.tv_sec.max(0) as u64 * 1_000_000 + t.tv_usec.max(0) as u64;
        self.root_cpu_ns = (micros(ru.ru_utime) + micros(ru.ru_stime)) * 1000;
        let code = if libc::WIFEXITED(status) {
            libc::WEXITSTATUS(status)
        } else if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            1
        };
        self.exit_code = Some(code);
        Ok(self.exit_code)
    }

    /// Measure the tree. Memory is the summed PSS of the live members. CPU time counts every
    /// member that ever lived, without counting a child twice once its parent has reaped it
    /// (the parent's children time then holds it). With `with_gpu`, VRAM and GPU busy % of the
    /// members on the selected GPU (NVML or DRM fdinfo); NaN busy % when it cannot be measured, or
    /// while a sleeping NVIDIA GPU has not been awake since the job started (`gpu_asleep`), and
    /// `vram_unmeasured` when the members' GPU memory cannot be read.
    pub fn sample(&mut self, with_gpu: bool) -> Result<JobSample> {
        let all = entries();
        let by_pid: HashMap<u32, &ProcessEntry> = all.iter().map(|e| (e.pid, e)).collect();
        let present = |id: &ProcId| by_pid.get(&id.pid).is_some_and(|e| e.start_time == id.start_time);
        let mut members: HashSet<ProcId> = HashSet::new();
        if self.exit_code.is_none()
            && by_pid.get(&self.root.pid).is_some_and(|e| self.root.start_time == 0 || e.id() == self.root)
        {
            members.insert(by_pid[&self.root.pid].id());
        }
        // Earlier members still alive keep being measured after they are reparented.
        members.extend(self.tracked.keys().filter(|id| present(id)).copied());
        // New descendants: repeat until no process has a member as its parent.
        loop {
            let pids: HashSet<u32> = members.iter().map(|m| m.pid).collect();
            let new: Vec<ProcId> =
                all.iter().filter(|e| pids.contains(&e.ppid) && !pids.contains(&e.pid)).map(|e| e.id()).collect();
            if new.is_empty() {
                break;
            }
            members.extend(new);
        }
        for id in &members {
            let e = by_pid[&id.pid];
            let seen = self.tracked.entry(*id).or_insert(Seen { cpu_ns: 0, ppid: e.ppid, gone: false, folded: false });
            seen.cpu_ns = seen.cpu_ns.max(e.cpu_ns + e.children_cpu_ns);
            seen.ppid = e.ppid;
        }
        // Members that vanished since the last sample: reaped by a tracked parent (fold their time
        // into it, see `fold_vanished`) or by someone else (keep their last time).
        let member_pids: HashSet<u32> = members.iter().map(|m| m.pid).collect();
        let vanished: Vec<ProcId> =
            self.tracked.iter().filter(|(id, s)| !s.gone && !members.contains(id)).map(|(id, _)| *id).collect();
        let folded = fold_vanished(&vanished, &self.tracked, &member_pids, self.root, self.exit_code.is_some());
        for (id, fold) in vanished.iter().zip(folded) {
            if let Some(seen) = self.tracked.get_mut(id) {
                (seen.gone, seen.folded) = (true, fold);
            }
        }
        let mut cpu_ns: u64 = 0;
        for (id, seen) in &self.tracked {
            if seen.folded {
                continue;
            }
            cpu_ns += if *id == self.root { seen.cpu_ns.max(self.root_cpu_ns) } else { seen.cpu_ns };
        }
        if !self.tracked.contains_key(&self.root) {
            cpu_ns += self.root_cpu_ns;
        }
        let mut memory = 0u64;
        let mut procs: Vec<ProcId> = Vec::new();
        for id in members.iter().filter(|id| !by_pid[&id.pid].zombie) {
            memory += memory_bytes(id.pid).unwrap_or(0);
            procs.push(*id);
        }
        procs.sort_by_key(|p| p.pid);
        self.peak_memory = self.peak_memory.max(memory);
        let (vram_mb, gpu_util_percent, gpu_asleep) = match (&mut self.gpu, with_gpu) {
            (Some(t), true) => {
                let u = t.measure(&procs.iter().map(|p| p.pid).collect());
                (u.vram_mb, u.busy_percent, u.asleep)
            }
            _ => (Some(0), 0.0, false),
        };
        Ok(JobSample {
            procs,
            cpu_time_ms: cpu_ns / 1_000_000,
            working_set_mb: memory >> 20,
            peak_commit_mb: self.peak_memory >> 20,
            vram_dedicated_mb: vram_mb.unwrap_or(0),
            vram_unmeasured: vram_mb.is_none(),
            gpu_util_percent,
            gpu_asleep,
            ..JobSample::default()
        })
    }
}

/// Which of the processes that vanished since the last sample have their CPU time in a tracked
/// ancestor's children time already, in the order of `vanished`. One whose parent is still a
/// member, or is the root rigsem itself reaped, was reaped by it. So was one whose parent vanished
/// in the same interval and folds itself: a parent's children time includes the children time of
/// the children it waited for, so a chain that ends between two samples (make → sh → gcc → as)
/// reaches the surviving ancestor in full. Without that, each lower link would be added again with
/// its last seen time. A process orphaned in that same interval (its parent exited first and init
/// reaped it) cannot be told apart from a waited one; its last seen time is then left out, which
/// undercounts that rare case instead of overcounting the common one.
fn fold_vanished(
    vanished: &[ProcId],
    tracked: &HashMap<ProcId, Seen>,
    member_pids: &HashSet<u32>,
    root: ProcId,
    root_reaped: bool,
) -> Vec<bool> {
    let by_pid: HashMap<u32, ProcId> = vanished.iter().map(|id| (id.pid, *id)).collect();
    let reaped_by_ancestor = |ppid: u32| member_pids.contains(&ppid) || (root_reaped && ppid == root.pid);
    vanished
        .iter()
        .map(|&start| {
            let mut id = start;
            // A chain of parents can be at most as long as the vanished set; the bound also stops a
            // loop built from stale parent PIDs.
            for _ in 0..=vanished.len() {
                let Some(seen) = tracked.get(&id) else { return false };
                if id == root {
                    return false;
                }
                if reaped_by_ancestor(seen.ppid) {
                    return true;
                }
                match by_pid.get(&seen.ppid) {
                    Some(&parent) if parent != id => id = parent,
                    _ => return false,
                }
            }
            false
        })
        .collect()
}

/// A plain child for a nested run (see `platform::plain_command`). rigsem ignores SIGINT while it
/// waits (`ignore_ctrl_c`) and an ignored signal survives `exec`, so the child gets the default
/// back, as in `Job::spawn`; the exit status is read by `Command::status`, which needs SIGCHLD.
pub fn plain_command(program: &Path, args: &[OsString]) -> Command {
    reset_ignored_sigchld();
    let mut cmd = Command::new(program);
    cmd.args(args);
    // SAFETY: the closure runs between fork and exec; it reads an atomic and calls signal, both
    // async-signal-safe, and allocates nothing.
    unsafe {
        cmd.pre_exec(|| {
            if child_should_reset_sigint() {
                libc::signal(libc::SIGINT, libc::SIG_DFL);
            }
            Ok(())
        });
    }
    cmd
}

/// With `SIGCHLD` ignored (inherited from whoever started rigsem) the kernel reaps exited
/// children itself and `wait4` fails with ECHILD, losing the exit code. Put back the default
/// (which the child then inherits, as the job's own waits need it); a handler is left alone.
fn reset_ignored_sigchld() {
    // SAFETY: a null new action only reads the current one into `old`, a valid out-value;
    // installing SIG_DFL touches no Rust state.
    unsafe {
        let mut old: libc::sigaction = std::mem::zeroed();
        if libc::sigaction(libc::SIGCHLD, std::ptr::null(), &mut old) == 0 && old.sa_sigaction == libc::SIG_IGN {
            libc::signal(libc::SIGCHLD, libc::SIG_DFL);
        }
    }
}

/// rigsem's own nice value.
pub(super) fn own_nice() -> libc::c_int {
    nice_of(0).unwrap_or(0)
}

/// The nice value of a process (0 = the caller), or None when it cannot be read.
pub(super) fn nice_of(pid: u32) -> Option<libc::c_int> {
    // SAFETY: errno is thread-local; getpriority can legitimately return -1, so clear it first.
    unsafe { *libc::__errno_location() = 0 };
    // SAFETY: plain syscall without pointers.
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };
    (nice != -1 || std::io::Error::last_os_error().raw_os_error() == Some(0)).then_some(nice)
}

/// The I/O priority of a process (0 = the caller), as `ioprio_get` returns it.
pub(super) fn ioprio_of(pid: u32) -> Option<libc::c_int> {
    // SAFETY: plain syscall without pointers.
    let v = unsafe { libc::syscall(libc::SYS_ioprio_get, IOPRIO_WHO_PROCESS, pid as libc::c_int) };
    libc::c_int::try_from(v).ok().filter(|&v| v >= 0)
}

fn own_ioprio() -> Option<libc::c_int> {
    ioprio_of(0)
}

/// The job's I/O priority: best-effort level 7, unless rigsem itself already runs in the idle
/// class (then the job keeps that; never raise anything).
pub(super) fn background_ioprio(own: Option<libc::c_int>) -> libc::c_int {
    match own {
        Some(p) if p >> IOPRIO_CLASS_SHIFT == IOPRIO_CLASS_IDLE => p,
        _ => BACKGROUND_IOPRIO,
    }
}

/// rigsem's CPU mask without its `reserve` highest-numbered CPUs, never fewer than one.
fn reserved_affinity(reserve: u32) -> Option<libc::cpu_set_t> {
    // SAFETY: an all-zero cpu_set_t is an empty set.
    let mut set: libc::cpu_set_t = unsafe { std::mem::zeroed() };
    // SAFETY: `set` is a valid buffer of the size passed.
    if unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut set) } != 0 {
        return None;
    }
    let max = 8 * size_of::<libc::cpu_set_t>();
    // SAFETY (CPU_ISSET / CPU_CLR): indices are below the set's capacity.
    let cpus: Vec<usize> = (0..max).filter(|&c| unsafe { libc::CPU_ISSET(c, &set) }).collect();
    let keep = cpus.len().saturating_sub(reserve as usize).max(1);
    for &c in cpus.get(keep..).unwrap_or(&[]) {
        unsafe { libc::CPU_CLR(c, &mut set) };
    }
    Some(set)
}

/// Did the child get the lowered priority? Reads back its nice value. A child that already
/// exited cannot be read; that is not a failure to lower anything.
fn priority_applied(pid: u32, target: libc::c_int) -> bool {
    nice_of(pid).is_none_or(|nice| nice >= target)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Job {
        sh_with(script, &LaunchOptions::default())
    }

    fn sh_with(script: &str, opts: &LaunchOptions) -> Job {
        let args: Vec<OsString> = vec!["-c".into(), script.into()];
        Job::spawn(Path::new("/bin/sh"), &args, opts).unwrap()
    }

    fn wait_exit(job: &mut Job) -> i32 {
        for _ in 0..300 {
            if let Some(code) = job.wait_timeout(Duration::from_millis(100)).unwrap() {
                return code;
            }
        }
        panic!("job did not exit");
    }

    #[test]
    fn exit_code_is_returned() {
        let mut job = sh("exit 7");
        assert_eq!(wait_exit(&mut job), 7);
        assert_eq!(job.wait_timeout(Duration::ZERO).unwrap(), Some(7));
    }

    #[test]
    fn signal_death_is_128_plus_signal() {
        let mut job = sh("kill -TERM $$; sleep 5");
        assert_eq!(wait_exit(&mut job), 128 + libc::SIGTERM);
    }

    #[test]
    fn tree_is_sampled_with_its_children() {
        // A shell that holds a ~200 MiB python child in memory for a few seconds.
        let mut job = sh(
            "python3 -c 'import time; b = bytearray(200*1024*1024); b[::4096] = b\"x\" * len(b[::4096]); time.sleep(3)'; exit 0",
        );
        let mut best = 0;
        let mut most_procs = 0;
        for _ in 0..40 {
            let s = job.sample(false).unwrap();
            best = best.max(s.working_set_mb);
            most_procs = most_procs.max(s.procs.len());
            if best >= 150 {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(best >= 150, "tree memory {best} MiB");
        assert!(most_procs >= 2, "{most_procs} processes");
        let s = job.sample(false).unwrap();
        assert!(s.peak_commit_mb >= best);
        assert!(s.procs.contains(&job.root()), "{:?}", s.procs);
        assert_eq!(wait_exit(&mut job), 0);
    }

    #[test]
    fn cpu_time_includes_finished_children_once() {
        // Two children of 0.4 s CPU each, reaped by the shell; the shell is reaped by us.
        let burn = "python3 -c 'import time; t=time.process_time()\nwhile time.process_time()-t<0.4: pass'";
        let mut job = sh(&format!("{burn}; {burn}"));
        let mut during = 0;
        while job.wait_timeout(Duration::from_millis(100)).unwrap().is_none() {
            during = during.max(job.sample(false).unwrap().cpu_time_ms);
        }
        let s = job.sample(false).unwrap();
        assert!(s.cpu_time_ms >= 750, "{} ms", s.cpu_time_ms);
        // Counted once, not once per child plus once in the shell's children time.
        assert!(s.cpu_time_ms < 1400, "{} ms", s.cpu_time_ms);
        assert!(during <= s.cpu_time_ms + 50, "{during} > {}", s.cpu_time_ms);
        assert!(s.procs.is_empty(), "{:?}", s.procs);
    }

    #[test]
    fn cpu_time_of_a_chain_ending_together_is_counted_once() {
        // root sh → sh mid.sh → sh leaf.sh → python (0.8 s CPU), like make → sh → gcc → as. The
        // burner is sampled while it runs; then it and both shells above it end before the next
        // sample. The root's children time holds all of it (each shell waited for its child), so
        // the burner's and the leaf shell's last seen times must not be added on top.
        let dir = std::env::temp_dir().join(format!("rigsem-chain-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let burn = dir.join("burn.py");
        std::fs::write(&burn, "import time\nt = time.process_time()\nwhile time.process_time() - t < 0.8: pass\n").unwrap();
        // `; true` keeps bash from exec-ing the last command, which would shorten the chain.
        std::fs::write(dir.join("leaf.sh"), format!("python3 '{}'; true\n", burn.display())).unwrap();
        std::fs::write(dir.join("mid.sh"), format!("/bin/sh '{}'; true\n", dir.join("leaf.sh").display())).unwrap();
        let mut job = sh(&format!("/bin/sh '{}'; sleep 1; true", dir.join("mid.sh").display()));
        let root = job.root();
        let mut chain = Vec::new();
        for _ in 0..200 {
            let s = job.sample(false).unwrap();
            if s.procs.len() >= 4 && s.cpu_time_ms >= 400 {
                chain = s.procs.into_iter().filter(|p| *p != root).collect();
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        assert_eq!(chain.len(), 3, "the chain was not sampled while the burner ran: {chain:?}");
        // Wait without sampling until all three are reaped (gone from /proc, not zombies).
        for _ in 0..500 {
            if chain.iter().all(|p| !Path::new(&format!("/proc/{}", p.pid)).exists()) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let after = job.sample(false).unwrap().cpu_time_ms;
        assert_eq!(wait_exit(&mut job), 0);
        let last = job.sample(false).unwrap().cpu_time_ms;
        let _ = std::fs::remove_dir_all(&dir);
        assert!(last >= 780, "{last} ms");
        // Counted once: about 0.85 s. Twice would be 0.8 s plus the burner's last seen 0.4 s or more.
        assert!(after < 1100 && last < 1100, "{after} ms, then {last} ms");
    }

    #[test]
    fn vanished_chains_fold_into_the_surviving_ancestor() {
        let id = |pid| ProcId { pid, start_time: u64::from(pid) };
        let seen = |ppid| Seen { cpu_ns: 1, ppid, gone: false, folded: false };
        let root = id(1);
        // 1 (member) → 2 → 3 → 4 vanished together; 7 → 8 vanished, 7's parent 6 is not tracked
        // (reaped elsewhere); 9 and 10 name each other as parent (stale PIDs).
        let tracked: HashMap<ProcId, Seen> = [(2, 1), (3, 2), (4, 3), (7, 6), (8, 7), (9, 10), (10, 9)]
            .into_iter()
            .map(|(p, pp)| (id(p), seen(pp)))
            .collect();
        let vanished: Vec<ProcId> = [4, 3, 2, 8, 7, 9, 10].into_iter().map(id).collect();
        let members: HashSet<u32> = [1].into();
        let folded = fold_vanished(&vanished, &tracked, &members, root, false);
        assert_eq!(folded, vec![true, true, true, false, false, false, false]);
        // The root itself never folds; its children do once rigsem reaped it.
        let tracked: HashMap<ProcId, Seen> = [(id(1), seen(99)), (id(2), seen(1)), (id(3), seen(2))].into();
        let vanished = vec![id(1), id(2), id(3)];
        assert_eq!(fold_vanished(&vanished, &tracked, &HashSet::new(), root, true), vec![false, true, true]);
        assert_eq!(fold_vanished(&vanished, &tracked, &HashSet::new(), root, false), vec![false, false, false]);
    }

    #[test]
    fn child_runs_at_lower_cpu_and_io_priority() {
        let mut job = sh("sleep 2");
        assert_eq!(nice_of(job.root().pid), Some(own_nice().max(BACKGROUND_NICE)));
        assert_eq!(ioprio_of(job.root().pid), Some(background_ioprio(own_ioprio())));
        assert_eq!(wait_exit(&mut job), 0);
    }

    #[test]
    fn priorities_are_optional() {
        let opts = LaunchOptions { below_normal: false, low_io_priority: false, ..LaunchOptions::default() };
        let mut job = sh_with("sleep 1", &opts);
        assert_eq!(nice_of(job.root().pid), Some(own_nice()));
        assert_eq!(wait_exit(&mut job), 0);
    }

    #[test]
    fn reserve_threads_leaves_the_highest_cpus_out() {
        // The affinity mask, not available_parallelism: in a container with a CPU quota that is smaller.
        let max = 8 * size_of::<libc::cpu_set_t>();
        // SAFETY: an all-zero cpu_set_t is an empty set and `own` is a valid buffer of the size passed.
        let mut own: libc::cpu_set_t = unsafe { std::mem::zeroed() };
        assert_eq!(unsafe { libc::sched_getaffinity(0, size_of::<libc::cpu_set_t>(), &mut own) }, 0);
        let total = (0..max).filter(|&c| unsafe { libc::CPU_ISSET(c, &own) }).count();
        let opts = LaunchOptions { reserve_threads: 1, ..LaunchOptions::default() };
        let mut job = sh_with("sleep 1", &opts);
        let status = std::fs::read_to_string(format!("/proc/{}/status", job.root().pid)).unwrap();
        let list = status.lines().find_map(|l| l.strip_prefix("Cpus_allowed_list:")).unwrap().trim().to_string();
        let allowed = parse_cpu_list(&list);
        assert_eq!(allowed.len(), (total - 1).max(1), "{list}");
        assert_eq!(wait_exit(&mut job), 0);
        // Asking for more than there is still leaves one CPU.
        let set = reserved_affinity(10_000).unwrap();
        assert_eq!((0..max).filter(|&c| unsafe { libc::CPU_ISSET(c, &set) }).count(), 1);
    }

    fn parse_cpu_list(list: &str) -> Vec<usize> {
        list.split(',')
            .flat_map(|part| match part.split_once('-') {
                Some((a, b)) => (a.parse().unwrap()..=b.parse().unwrap()).collect::<Vec<usize>>(),
                None => vec![part.parse().unwrap()],
            })
            .collect()
    }

    #[test]
    fn io_priority_never_rises() {
        let idle5 = (IOPRIO_CLASS_IDLE << IOPRIO_CLASS_SHIFT) | 5;
        assert_eq!(background_ioprio(Some(idle5)), idle5);
        assert_eq!(background_ioprio(Some(0)), BACKGROUND_IOPRIO);
        assert_eq!(background_ioprio(Some(IOPRIO_CLASS_BE << IOPRIO_CLASS_SHIFT)), BACKGROUND_IOPRIO);
        assert_eq!(background_ioprio(None), BACKGROUND_IOPRIO);
    }

    #[test]
    fn root_identity_has_a_start_time() {
        let mut job = sh("sleep 1");
        assert!(job.root().start_time > 0);
        assert!(crate::platform::is_alive(&job.root()));
        assert!(!crate::platform::is_alive(&ProcId { start_time: job.root().start_time + 1, ..job.root() }));
        assert_eq!(wait_exit(&mut job), 0);
        assert!(!crate::platform::is_alive(&job.root()));
    }

    #[test]
    fn systemd_scope_holds_the_tree_when_available() {
        let opts = LaunchOptions {
            systemd_scope: Some(crate::platform::ScopeWeights { cpu: 10, io: 10 }),
            ..LaunchOptions::default()
        };
        let mut job = sh_with("sleep 1 & wait; exit 4", &opts);
        match scope::placement() {
            Err(why) => {
                // CI, containers, SSH, or a test run inside a scope with a memory limit.
                eprintln!("no systemd scope here ({}); the job ran with nice only", why.reason);
                assert!(job.scope().is_none());
            }
            Ok(_) => {
                let name = job.scope().expect("job should be in a scope").to_string();
                let cgroup = |pid: u32| std::fs::read_to_string(format!("/proc/{pid}/cgroup")).unwrap();
                let own = cgroup(job.root().pid);
                let path = own.lines().find_map(|l| l.strip_prefix("0::")).unwrap().trim().to_string();
                assert!(path.ends_with(&format!("/{}/{name}", scope::SLICE)), "{path}");
                let weight = std::fs::read_to_string(format!("/sys/fs/cgroup{path}/cpu.weight")).unwrap();
                assert_eq!(weight.trim(), "10");
                assert_eq!(nice_of(job.root().pid), Some(own_nice().max(BACKGROUND_NICE)));
                // The child the shell starts after exec lands in the same scope.
                let mut child = None;
                for _ in 0..50 {
                    child = job.sample(false).unwrap().procs.into_iter().find(|p| *p != job.root());
                    if child.is_some() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(20));
                }
                let child = child.expect("the shell's child was not sampled");
                assert!(cgroup(child.pid).contains(&name));
            }
        }
        assert_eq!(wait_exit(&mut job), 4);
    }

    #[test]
    fn a_sleeping_gpu_makes_an_unmeasured_sample() {
        use super::super::gpu::{Adapter, Vendor};
        let root = std::env::temp_dir().join(format!("rigsem-job-pci-{}", std::process::id()));
        let slot = "0000:7e:00.0";
        std::fs::create_dir_all(root.join(slot).join("power")).unwrap();
        std::fs::write(root.join(slot).join("power").join("runtime_status"), "suspended\n").unwrap();
        let info = crate::types::GpuInfo {
            name: "NVIDIA GPU 10DE:2860".into(),
            adapter_id: format!("pci-{slot}"),
            dedicated_total_mb: 0,
            integrated: false,
        };
        let mut job = sh("sleep 2");
        job.gpu = Some(Tracker::for_test(Adapter { info, slot: slot.into(), vendor: Vendor::Nvidia }, &root));
        let s = job.sample(true).unwrap();
        assert!(s.gpu_asleep && s.gpu_util_percent.is_nan() && s.vram_dedicated_mb == 0, "{s:?}");
        // Without a GPU sample nothing is said about the GPU.
        let s = job.sample(false).unwrap();
        assert!(!s.gpu_asleep && s.gpu_util_percent == 0.0, "{s:?}");
        assert_eq!(wait_exit(&mut job), 0);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn missing_program_is_an_error() {
        assert!(Job::spawn(Path::new("/nonexistent/rigsem-test"), &[], &LaunchOptions::default()).is_err());
    }
}
