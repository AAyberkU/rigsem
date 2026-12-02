//! A job: one child process tree with soft background priorities.
//!
//! macOS has no job objects, so the tree is found by parent PID on every sample. Descendants
//! that were seen once stay tracked after they are reparented to launchd. Priorities are set in
//! the child between `fork` and `exec` and are inherited by everything it starts:
//! - CPU: nice +10 (`setpriority`), the Below Normal equivalent.
//! - Disk: the utility I/O policy (`setiopolicy_np`), which only yields to other work under load.
//! - Opt-in (`LaunchOptions::background_qos`): the system background band
//!   (`setpriority(PRIO_DARWIN_PROCESS, 0, PRIO_DARWIN_BG)`, what `taskpolicy -b` does). The job
//!   then gets the CPU only when nothing else wants it and its I/O is throttled hard.
//!
//! The child stays in rigsem's process group, so a Ctrl+C at the terminal reaches it directly.
//! Nothing here kills, suspends or caps the job, except `kill_tree` at its maximum run time
//! (`rigsem run --max-time`).

use super::gpu;
use super::process::{ProcessEntry, child_should_reset_sigint, entries, entry, usage};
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
const BACKGROUND_NICE: libc::c_int = 10;

/// `IOPOL_TYPE_DISK`, `IOPOL_SCOPE_PROCESS` and `IOPOL_UTILITY` from `<sys/resource.h>`.
const IOPOL_TYPE_DISK: libc::c_int = 0;
const IOPOL_SCOPE_PROCESS: libc::c_int = 0;
const IOPOL_UTILITY: libc::c_int = 4;

unsafe extern "C" {
    fn setiopolicy_np(iotype: libc::c_int, scope: libc::c_int, policy: libc::c_int) -> libc::c_int;
}

/// Base priority of a process in the background band (`MAXPRI_THROTTLE` in the kernel).
const BACKGROUND_BAND_PRIORITY: i32 = 4;

/// How often `wait_timeout` checks whether the child has exited.
const POLL: Duration = Duration::from_millis(20);

pub struct Job {
    root: ProcId,
    exit_code: Option<i32>,
    /// CPU time of the root (and the children it waited for) as reported when it was reaped, ns.
    root_cpu_ns: u64,
    /// Last seen CPU time of every process that was ever a member, ns. Finished members stay.
    tracked: HashMap<ProcId, u64>,
    peak_footprint: u64,
    /// GPU time per member PID (ns) and the time of the previous GPU sample.
    gpu_prev: HashMap<u32, u64>,
    gpu_last: std::time::Instant,
}

impl Job {
    /// Start `program args` with inherited stdio, cwd and environment, applying `opts`.
    pub fn spawn(program: &Path, args: &[OsString], opts: &LaunchOptions) -> Result<Job> {
        let (nice, low_io, reset_sigint) = (opts.below_normal, opts.low_io_priority, child_should_reset_sigint());
        let background = opts.background_qos;
        // Raising the nice value is always allowed, lowering it is not: never go below our own.
        let target = own_nice().max(BACKGROUND_NICE);
        let mut cmd = Command::new(program);
        cmd.args(args).envs(opts.env.iter().map(|(k, v)| (k, v)));
        // SAFETY: the closure runs between fork and exec and only makes plain syscalls
        // (signal, setpriority, setiopolicy_np); it allocates nothing. Failures are ignored on
        // purpose: a job without a lowered priority still runs (fail open).
        unsafe {
            cmd.pre_exec(move || {
                if reset_sigint {
                    // rigsem ignores Ctrl+C while it waits; an ignored signal would survive exec.
                    libc::signal(libc::SIGINT, libc::SIG_DFL);
                }
                if nice {
                    libc::setpriority(libc::PRIO_PROCESS, 0, target);
                }
                if low_io {
                    setiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS, IOPOL_UTILITY);
                }
                if background {
                    // Inherited by every descendant and kept across exec.
                    libc::setpriority(libc::PRIO_DARWIN_PROCESS, 0, libc::PRIO_DARWIN_BG);
                }
                Ok(())
            });
        }
        reset_ignored_sigchld();
        let child = cmd.spawn().with_context(|| format!("cannot start {}", program.display()))?;
        // Dropping the handle neither waits nor kills; the exit status is read with `wait4`.
        let pid = child.id();
        if nice && !priority_applied(pid, target) {
            eprintln!("rigsem: warning: could not lower the job's priority; it runs at normal priority");
        }
        if background && !background_applied(pid) {
            eprintln!("rigsem: warning: could not move the job to the background band; it runs at its normal priority");
        }
        let root = ProcId { pid, start_time: entry(pid).map_or(0, |e| e.start_time) };
        Ok(Job {
            root,
            exit_code: None,
            root_cpu_ns: 0,
            tracked: HashMap::new(),
            peak_footprint: 0,
            gpu_prev: HashMap::new(),
            gpu_last: std::time::Instant::now(),
        })
    }

    pub fn root(&self) -> ProcId {
        self.root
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
        // SAFETY: zeroed rusage is a valid out-value; `status` is a valid out-pointer.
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

    /// GPU busy % of the job: GPU time of the user clients created by the members, over wall time.
    /// The driver adds GPU time to the counter in chunks every few seconds, so a window without a
    /// change is not "0%" while a member holds a GPU client: it is NaN (no information yet) and the
    /// next change is averaged over the whole time since the last one. NaN also when the machine
    /// has no such clients at all (unmeasured). Members without any GPU client use 0%.
    fn gpu_percent(&mut self, procs: &[ProcId]) -> f32 {
        let Some(now) = gpu::gpu_time_by_pid() else { return f32::NAN };
        let mut mine: HashMap<u32, u64> = procs.iter().filter_map(|p| now.get(&p.pid).map(|&ns| (p.pid, ns))).collect();
        // Members were born after the job started, so a PID missing from the previous sample counts from 0.
        let delta: u64 = mine.iter().map(|(pid, ns)| ns.saturating_sub(self.gpu_prev.get(pid).copied().unwrap_or(0))).sum();
        // A live member missing from this walk keeps its last value, so its GPU time is not counted
        // again from 0 when it shows up in a later walk.
        for p in procs {
            if let Some(&ns) = self.gpu_prev.get(&p.pid) {
                mine.entry(p.pid).or_insert(ns);
            }
        }
        self.gpu_prev = mine;
        if delta == 0 && !self.gpu_prev.is_empty() {
            return f32::NAN;
        }
        let wall_ns = self.gpu_last.elapsed().as_nanos() as u64;
        self.gpu_last = std::time::Instant::now();
        gpu::percent_of(delta, wall_ns)
    }

    /// Measure the tree. With `with_gpu`, `gpu_util_percent` is the job's own GPU busy %
    /// (per-process GPU time from IOKit), NaN when it cannot be measured. Per-job VRAM stays 0
    /// (unified memory is already part of the footprint).
    pub fn sample(&mut self, with_gpu: bool) -> Result<JobSample> {
        let all = entries();
        let live: HashMap<u32, ProcId> = all.iter().map(|e| (e.pid, e.id())).collect();
        let mut members: HashSet<ProcId> = HashSet::new();
        if self.exit_code.is_none()
            && live.get(&self.root.pid).is_some_and(|id| self.root.start_time == 0 || *id == self.root)
        {
            members.insert(live[&self.root.pid]);
        }
        // Earlier members that are still alive keep being measured after they are reparented.
        members.extend(self.tracked.keys().filter(|id| live.get(&id.pid) == Some(id)).copied());
        // New descendants: repeat until no live process has a member as its parent.
        loop {
            let pids: HashSet<u32> = members.iter().map(|m| m.pid).collect();
            let new: Vec<ProcId> =
                all.iter().filter(|e| pids.contains(&e.ppid) && !pids.contains(&e.pid)).map(|e| e.id()).collect();
            if new.is_empty() {
                break;
            }
            members.extend(new);
        }
        let mut footprint = 0u64;
        let mut procs: Vec<ProcId> = Vec::new();
        for id in members {
            let Some(u) = usage(id.pid) else { continue };
            footprint += u.footprint;
            let cpu = self.tracked.entry(id).or_insert(0);
            *cpu = (*cpu).max(u.cpu_ns);
            procs.push(id);
        }
        procs.sort_by_key(|p| p.pid);
        self.peak_footprint = self.peak_footprint.max(footprint);
        let tracked_ns: u64 = self.tracked.values().sum();
        let gpu_util_percent = if with_gpu { self.gpu_percent(&procs) } else { 0.0 };
        Ok(JobSample {
            procs,
            cpu_time_ms: tracked_ns.max(self.root_cpu_ns) / 1_000_000,
            working_set_mb: footprint >> 20,
            peak_commit_mb: self.peak_footprint >> 20,
            gpu_util_percent,
            ..JobSample::default()
        })
    }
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

/// With `SIGCHLD` ignored (inherited from whoever started rigsem) exited children are reaped
/// automatically and `wait4` fails with ECHILD, losing the exit code. Put back the default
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
fn own_nice() -> libc::c_int {
    nice_of(0).unwrap_or(0)
}

/// The nice value of a process (0 = the caller), or None when it cannot be read.
fn nice_of(pid: u32) -> Option<libc::c_int> {
    // SAFETY: errno is thread-local; getpriority can legitimately return -1, so clear it first.
    unsafe { *libc::__error() = 0 };
    // SAFETY: plain syscall without pointers.
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, pid as libc::id_t) };
    (nice != -1 || std::io::Error::last_os_error().raw_os_error() == Some(0)).then_some(nice)
}

/// Did the child get the lowered priority? Reads back its nice value. A child that already
/// exited cannot be read; that is not a failure to lower anything.
fn priority_applied(pid: u32, target: libc::c_int) -> bool {
    nice_of(pid).is_none_or(|nice| nice >= target)
}

/// The base priority of a process (0 = the caller), or None when it cannot be read. A process
/// in the background band reports `BACKGROUND_BAND_PRIORITY`.
fn task_priority(pid: u32) -> Option<i32> {
    let size = std::mem::size_of::<libc::proc_taskinfo>() as libc::c_int;
    let mut task = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let pid = if pid == 0 { std::process::id() } else { pid };
    // SAFETY: the buffer is `size` bytes of writable memory.
    let got = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTASKINFO, 0, task.as_mut_ptr().cast(), size) };
    // SAFETY: proc_pidinfo filled the whole struct when it returned its size.
    (got == size).then(|| unsafe { task.assume_init() }.pti_priority)
}

/// Is the child in the background band? A child that already exited cannot be read; that is not
/// a failure either.
fn background_applied(pid: u32) -> bool {
    task_priority(pid).is_none_or(|p| p <= BACKGROUND_BAND_PRIORITY)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Job {
        let args: Vec<OsString> = vec!["-c".into(), script.into()];
        Job::spawn(Path::new("/bin/sh"), &args, &LaunchOptions::default()).unwrap()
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
        // A shell that holds a ~200 MiB perl child in memory for a few seconds. Not python3: on a
        // Mac without the Command Line Tools /usr/bin/python3 is a stub that opens an install dialog.
        let mut job = sh("perl -e '$b = \"x\" x (200 * 1024 * 1024); sleep 3'; exit 0");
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
        assert!(best >= 150, "tree footprint {best} MiB");
        assert!(most_procs >= 2, "{most_procs} processes");
        let s = job.sample(false).unwrap();
        assert!(s.peak_commit_mb >= best);
        assert!(s.procs.contains(&job.root()), "{:?}", s.procs);
        // The job outlives the check; wait for it so no process is left behind.
        assert_eq!(wait_exit(&mut job), 0);
    }

    #[test]
    fn cpu_time_includes_finished_children() {
        let mut job = sh("perl -MTime::HiRes=time -e '$t = time; 1 while time - $t < 0.6'");
        assert_eq!(wait_exit(&mut job), 0);
        let s = job.sample(false).unwrap();
        assert!(s.cpu_time_ms >= 300, "{} ms", s.cpu_time_ms);
        assert!(s.procs.is_empty(), "{:?}", s.procs);
    }

    #[test]
    fn child_runs_at_lower_priority() {
        let mut job = sh("sleep 2");
        assert_eq!(nice_of(job.root().pid), Some(own_nice().max(BACKGROUND_NICE)));
        assert_eq!(wait_exit(&mut job), 0);
    }

    /// The band is set between fork and exec and inherited: the job and its child are in it.
    #[test]
    fn background_qos_puts_the_job_tree_in_the_background_band() {
        let opts = LaunchOptions { background_qos: true, ..LaunchOptions::default() };
        let mut job = Job::spawn(Path::new("/bin/sh"), &["-c".into(), "sleep 3 & wait".into()], &opts).unwrap();
        assert_eq!(task_priority(job.root().pid), Some(BACKGROUND_BAND_PRIORITY));
        let mut child = None;
        for _ in 0..50 {
            child = entries().into_iter().find(|e| e.ppid == job.root().pid);
            if child.is_some() {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        let child = child.expect("the job's child shows up");
        assert_eq!(task_priority(child.pid), Some(BACKGROUND_BAND_PRIORITY));
        assert_eq!(wait_exit(&mut job), 0);
    }

    /// Without the option the job is not moved into the band (unless rigsem itself runs in it).
    #[test]
    fn default_qos_keeps_the_normal_band() {
        let own = task_priority(0).unwrap();
        let mut job = sh("sleep 1");
        assert_eq!(task_priority(job.root().pid), Some(own));
        assert_eq!(wait_exit(&mut job), 0);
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

    unsafe extern "C" {
        fn getiopolicy_np(iotype: libc::c_int, scope: libc::c_int) -> libc::c_int;
    }

    /// Extra argument that tells `io_policy_child` it runs as the job of `job_gets_the_utility_io_policy`.
    const IO_POLICY_CHILD: &str = "rigsem-io-policy-child";

    /// The disk I/O policy of this process.
    fn own_io_policy() -> libc::c_int {
        // SAFETY: plain call without pointers.
        unsafe { getiopolicy_np(IOPOL_TYPE_DISK, IOPOL_SCOPE_PROCESS) }
    }

    /// Not a test of its own: `job_gets_the_utility_io_policy` runs this test binary as a job with
    /// only this test selected, and it exits with its own I/O policy as the exit code.
    #[test]
    #[ignore = "helper process of job_gets_the_utility_io_policy"]
    fn io_policy_child() {
        if std::env::args().any(|a| a == IO_POLICY_CHILD) {
            std::process::exit(own_io_policy());
        }
    }

    /// The policy is set between fork and exec, so the exec'd program reads it itself.
    #[test]
    fn job_gets_the_utility_io_policy() {
        let exe = std::env::current_exe().unwrap();
        let args: Vec<OsString> =
            ["platform::macos::job::tests::io_policy_child", "--exact", "--ignored", "--test-threads=1", IO_POLICY_CHILD]
                .into_iter()
                .map(OsString::from)
                .collect();
        let mut job = Job::spawn(&exe, &args, &LaunchOptions::default()).unwrap();
        assert_eq!(wait_exit(&mut job), IOPOL_UTILITY);
        // Without the option the job inherits the policy of its parent.
        let opts = LaunchOptions { low_io_priority: false, ..LaunchOptions::default() };
        let mut job = Job::spawn(&exe, &args, &opts).unwrap();
        assert_eq!(wait_exit(&mut job), own_io_policy());
    }

    #[test]
    fn missing_program_is_an_error() {
        assert!(Job::spawn(Path::new("/nonexistent/rigsem-test"), &[], &LaunchOptions::default()).is_err());
    }
}
