//! A job: one child process tree inside a job object, with soft background priorities.
//!
//! The job object carries a Below Normal priority-class limit and, optionally, an affinity
//! limit. It never sets kill-on-close, silent breakaway or a CPU-rate limit: closing rigsem (or
//! this handle) leaves the job running. Two things can end a job, both off by default:
//! - `kill_tree` (`TerminateJobObject`) at its maximum run time (`rigsem run --max-time`);
//! - two runaway limits, a job-wide memory (commit) ceiling and an active process ceiling
//!   (`LaunchOptions::memory_limit_mb`, `active_process_limit`). The system enforces them (a
//!   commit past the ceiling fails, a process past the ceiling is not started). They also arrive
//!   on a completion port that the job is associated with, and then `Job::limit_hit` reports
//!   which one was hit and rigsem ends the job.
//!
//! Whichever fires first is the one reported: `kill_tree` reads the port before it ends the job
//! and stops watching it afterwards, so a limit hit queued before the deadline wins and nothing
//! the dying tree reports later is counted as a limit hit.
//!
//! Breakaway is not allowed by default, so every descendant stays in the job and job
//! accounting covers the whole tree. When a job allows it, Git Bash (MSYS) starts every program
//! it runs with `CREATE_BREAKAWAY_FROM_JOB`, and a forked bash child that runs another MSYS
//! program leaves that program with a dead parent, out of reach of the tracking below.
//! `LaunchOptions::allow_breakaway` turns breakaway on for programs that insist on it.
//!
//! Some descendants leave the job object anyway: packaged (Microsoft Store / MSIX) programs
//! started through an app execution alias, such as the Store Python behind a venv's
//! python.exe, are created by the system in their own job, and with breakaway allowed a
//! program's children can leave too. Sampling therefore also adopts descendants of tracked
//! processes (by parent PID, from a Toolhelp snapshot at most every `ESCAPE_SCAN_INTERVAL`) and
//! measures them alongside the job.

use super::super::LaunchOptions;
use super::gpu::{self, ProcessGpuCounters};
use super::mib;
use super::process::{
    self, apply_background_priorities, cpu_time_ms, creation_time, is_running, memory_counters, open_process, own,
    process_entries, raw,
};
use crate::types::{JobSample, LimitKind, ProcId};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_MORE_DATA, HANDLE, INVALID_HANDLE_VALUE};
use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows::Win32::System::IO::{CreateIoCompletionPort, GetQueuedCompletionStatus, OVERLAPPED};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_ACTIVE_PROCESS,
    JOB_OBJECT_LIMIT_AFFINITY, JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_JOB_MEMORY, JOB_OBJECT_LIMIT_PRIORITY_CLASS,
    JOBOBJECT_ASSOCIATE_COMPLETION_PORT, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION, JOBOBJECT_BASIC_LIMIT_INFORMATION,
    JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOBOBJECTINFOCLASS,
    JobObjectAssociateCompletionPortInformation, JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList,
    JobObjectExtendedLimitInformation, QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, CreateProcessW, GetCurrentProcess,
    GetExitCodeProcess, GetProcessAffinityMask, PROCESS_ACCESS_RIGHTS, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_TERMINATE, PROCESS_VM_READ,
    STARTF_USESHOWWINDOW, STARTF_USESTDHANDLES, STARTUPINFOW, STARTUPINFOW_FLAGS, SetPriorityClass, TerminateProcess,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE;
use windows::core::{BOOL, HRESULT, PCWSTR};

/// How often sampling looks for descendants that escaped the job object.
const ESCAPE_SCAN_INTERVAL: Duration = Duration::from_secs(2);

/// While runaway limits are on, `wait_timeout` looks at the completion port this often.
const LIMIT_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// `JOB_OBJECT_MSG_ACTIVE_PROCESS_LIMIT` and `JOB_OBJECT_MSG_JOB_MEMORY_LIMIT`: the windows crate
/// does not export the message codes.
const MSG_ACTIVE_PROCESS_LIMIT: u32 = 3;
const MSG_JOB_MEMORY_LIMIT: u32 = 10;

const MEMBER_ACCESS: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(
    PROCESS_QUERY_LIMITED_INFORMATION.0 | PROCESS_SYNCHRONIZE.0 | PROCESS_VM_READ.0 | PROCESS_SET_INFORMATION.0,
);
const MEMBER_ACCESS_MIN: PROCESS_ACCESS_RIGHTS =
    PROCESS_ACCESS_RIGHTS(PROCESS_QUERY_LIMITED_INFORMATION.0 | PROCESS_SYNCHRONIZE.0);

pub struct Job {
    child: RootProcess,
    root: ProcId,
    /// None when the job object could not be created or assigned; sampling then covers the root.
    job: Option<OwnedHandle>,
    /// Completion port the job reports limit hits to; only when a runaway limit is on.
    port: Option<OwnedHandle>,
    /// The first runaway limit that was hit (the job is ended when it is set).
    limit_hit: Option<LimitKind>,
    opts: LaunchOptions,
    /// Open handles of the job's members (or just the root without a job), by PID. Holding a
    /// handle keeps its PID from being reused, so a PID that stays listed is the same process.
    members: HashMap<u32, Member>,
    /// Descendants outside the job object (see the module docs), by PID.
    adopted: HashMap<u32, Member>,
    /// CPU time and peak commit of adopted processes that have exited.
    adopted_done: Totals,
    last_escape_scan: Option<Instant>,
    gpu: GpuState,
    exit_code: Option<i32>,
}

struct Member {
    handle: OwnedHandle,
    id: ProcId,
}

#[derive(Debug, Default, Clone, Copy)]
struct Totals {
    cpu_ms: u64,
    peak_commit_bytes: u64,
}

impl Totals {
    fn of_handle(h: HANDLE) -> Result<Totals> {
        Ok(Totals {
            cpu_ms: cpu_time_ms(h)?,
            peak_commit_bytes: memory_counters(h).map_or(0, |c| c.PeakPagefileUsage as u64),
        })
    }

    /// Best effort: a process we cannot read counts as zero.
    fn of(m: &Member) -> Totals {
        Totals::of_handle(raw(&m.handle)).unwrap_or_default()
    }

    fn add(self, o: Totals) -> Totals {
        Totals { cpu_ms: self.cpu_ms + o.cpu_ms, peak_commit_bytes: self.peak_commit_bytes + o.peak_commit_bytes }
    }
}

/// A plain child for a nested run (see `platform::plain_command`). `ignore_ctrl_c` installs a
/// handler routine, which children do not inherit: the child shares the console and gets Ctrl+C
/// and Ctrl+Break as usual.
pub fn plain_command(program: &Path, args: &[OsString]) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args);
    cmd
}

enum GpuState {
    NotOpened,
    Open { counters: ProcessGpuCounters, adapter: Option<String> },
    Unavailable,
}

impl Job {
    /// Start `program args` with inherited stdio, cwd and environment, inside a new job
    /// object, applying `opts` to the whole tree. Never sets kill-on-close.
    pub fn spawn(program: &Path, args: &[OsString], opts: &LaunchOptions) -> Result<Job> {
        let mut flags = CREATE_SUSPENDED.0;
        if opts.below_normal {
            flags |= BELOW_NORMAL_PRIORITY_CLASS.0;
        }
        let background = if opts.background_windows { spawn_background(program, args, flags, opts) } else { Ok(None) };
        let mut child = match background {
            Ok(Some(raw)) => RootProcess::Raw(raw),
            // Not applicable (a batch file, an argument with a NUL, ...) or the call failed: the
            // normal launch below still works, only without the window hint.
            Ok(None) | Err(_) => RootProcess::Std(
                Command::new(program)
                    .args(args)
                    .envs(opts.env.iter().map(|(k, v)| (k, v)))
                    .creation_flags(flags)
                    .spawn()
                    .with_context(|| format!("cannot start {}", program.display()))?,
            ),
        };
        let process = child.handle();

        // Everything that can fail happens while the child is still suspended, so a failure
        // leaves no half-started process behind.
        let started = creation_time(process).and_then(|start_time| {
            let job = create_job(opts).ok().filter(|job| assign(job, process).is_ok());
            let port = job.as_ref().filter(|_| runaway_limits(opts)).and_then(|job| watch_limits(job).ok());
            apply_background_priorities(process, opts);
            process::resume(process)?;
            Ok((start_time, job, port))
        });
        let (start_time, job, port) = match started {
            Ok(v) => v,
            Err(e) => {
                abandon_suspended(&mut child, process);
                return Err(e.context(format!("cannot start {}", program.display())));
            }
        };
        let root = ProcId { pid: child.id(), start_time };
        Ok(Job {
            child,
            root,
            job,
            port,
            limit_hit: None,
            opts: opts.clone(),
            members: HashMap::new(),
            adopted: HashMap::new(),
            adopted_done: Totals::default(),
            last_escape_scan: None,
            gpu: GpuState::NotOpened,
            exit_code: None,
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
        // u32::MAX would mean INFINITE; the longest finite wait is one less.
        let process = self.root_handle();
        let deadline = Instant::now() + timeout;
        loop {
            // With a runaway limit on, wait in short slices to notice a limit hit promptly.
            let mut slice = deadline.saturating_duration_since(Instant::now());
            if self.port.is_some() {
                slice = slice.min(LIMIT_POLL_INTERVAL);
            }
            let ms = u32::try_from(slice.as_millis()).unwrap_or(u32::MAX).min(u32::MAX - 1);
            if process::wait(process, ms)? {
                break;
            }
            self.poll_limits();
            if Instant::now() >= deadline {
                return Ok(None);
            }
        }
        let mut code = 0u32;
        // SAFETY: valid process handle and out pointer.
        unsafe { GetExitCodeProcess(process, &mut code) }.context("GetExitCodeProcess")?;
        // Exit codes are DWORDs; NTSTATUS-style codes (0xC000...) become negative like in std.
        self.exit_code = Some(code as i32);
        Ok(self.exit_code)
    }

    /// Kill the whole tree: `TerminateJobObject` ends every process in the job object, and the
    /// descendants that left it (adopted ones, found by a fresh scan first) are terminated one
    /// by one. Used only at a job's maximum run time; a runaway limit ends the job by itself
    /// (`poll_limits`).
    pub fn kill_tree(&mut self) -> Result<()> {
        // A runaway limit that fired before the deadline is the reason the job ends (see the
        // module docs); after this, nothing on the port is counted as a limit hit.
        self.poll_limits();
        self.port = None;
        // Find descendants outside the job before the job dies and their parents vanish.
        let pids = self.member_pids().unwrap_or_default();
        self.sync_members(&pids);
        self.last_escape_scan = None;
        self.track_escaped();
        let mut failed = None;
        match &self.job {
            Some(job) => {
                // SAFETY: valid job handle owned by `self`.
                if let Err(e) = unsafe { TerminateJobObject(raw(job), 1) } {
                    failed = Some(anyhow::Error::new(e).context("TerminateJobObject"));
                }
            }
            None => {
                // SAFETY: valid process handle with PROCESS_TERMINATE access (std and CreateProcessW give all access).
                let _ = unsafe { TerminateProcess(self.root_handle(), 1) };
            }
        }
        for m in self.adopted.values() {
            // The tracked handle has no terminate right; open the same process again, and only
            // when it is still the one we adopted (PIDs are reused).
            if let Ok(h) = open_process(m.id.pid, PROCESS_TERMINATE | PROCESS_QUERY_LIMITED_INFORMATION)
                && creation_time(raw(&h)).is_ok_and(|t| t == m.id.start_time)
            {
                // SAFETY: valid handle with PROCESS_TERMINATE access.
                let _ = unsafe { TerminateProcess(raw(&h), 1) };
            }
        }
        failed.map_or(Ok(()), Err)
    }

    /// Measure the tree. `with_gpu` = also read GPU counters (more expensive).
    /// Also applies memory/IO priority to members that joined since the last call.
    pub fn sample(&mut self, with_gpu: bool) -> Result<JobSample> {
        self.poll_limits();
        let pids = self.member_pids()?;
        self.sync_members(&pids);
        self.track_escaped();
        let tracked = || self.members.values().chain(self.adopted.values());
        let mut procs: Vec<ProcId> = tracked().map(|m| m.id).collect();
        procs.sort_by_key(|p| p.pid);
        let working_set: u64 =
            tracked().filter_map(|m| memory_counters(raw(&m.handle)).ok()).map(|c| c.WorkingSetSize as u64).sum();
        let totals = self.accounting()?;
        let mut sample = JobSample {
            procs,
            cpu_time_ms: totals.cpu_ms,
            working_set_mb: mib(working_set),
            peak_commit_mb: mib(totals.peak_commit_bytes),
            ..Default::default()
        };
        if with_gpu {
            let live: HashSet<u32> = sample.procs.iter().map(|p| p.pid).collect();
            let usage = self.gpu_usage(&live);
            sample.vram_dedicated_mb = usage.dedicated_mb;
            sample.vram_shared_mb = usage.shared_mb;
            sample.gpu_util_percent = usage.util_percent;
        }
        Ok(sample)
    }

    /// The runaway limit that stopped the job, if any. Reads the completion port once more, so
    /// a hit queued just before the job ended is not missed.
    pub fn limit_hit(&mut self) -> Option<LimitKind> {
        self.poll_limits();
        self.limit_hit
    }

    /// Read the completion port; on the first limit message end the job. The system already made
    /// the allocation or the process start fail; ending the job stops a program that keeps going
    /// or retries (a fork bomb, a leak that catches the failed allocation).
    fn poll_limits(&mut self) {
        let (Some(port), Some(job)) = (&self.port, &self.job) else { return };
        if self.limit_hit.is_some() {
            return;
        }
        while let Some(message) = next_message(raw(port)) {
            let hit = if message == MSG_JOB_MEMORY_LIMIT {
                LimitKind::Memory
            } else if message == MSG_ACTIVE_PROCESS_LIMIT {
                LimitKind::Processes
            } else {
                continue;
            };
            self.limit_hit = Some(hit);
            // SAFETY: valid job handle. Ending the job is the point of the limit; if it fails the
            // job runs on and the exit code still reports the hit.
            let _ = unsafe { TerminateJobObject(raw(job), super::super::LIMIT_EXIT_CODE as u32) };
            return;
        }
    }

    fn root_handle(&self) -> HANDLE {
        self.child.handle()
    }

    /// PIDs of the live members: the job's process list, or just the root without a job.
    fn member_pids(&self) -> Result<Vec<u32>> {
        match &self.job {
            Some(job) => job_pids(raw(job)),
            None => Ok(if is_running(self.root_handle()) { vec![self.root.pid] } else { Vec::new() }),
        }
    }

    /// Drop members that left, open and adjust members that joined.
    fn sync_members(&mut self, pids: &[u32]) {
        self.members.retain(|pid, _| pids.contains(pid));
        for &pid in pids {
            if !self.members.contains_key(&pid)
                && let Some(member) = self.open_member(pid)
            {
                self.members.insert(pid, member);
            }
        }
    }

    fn open_member(&self, pid: u32) -> Option<Member> {
        let handle = open_tracked(pid)?;
        // The PID could have been reused between listing and opening; keep only real members.
        if let Some(job) = &self.job
            && !in_job(raw(&handle), raw(job))
        {
            return None;
        }
        let start_time = creation_time(raw(&handle)).ok()?;
        if pid != self.root.pid {
            apply_background_priorities(raw(&handle), &self.opts);
        }
        Some(Member { handle, id: ProcId { pid, start_time } })
    }

    /// Forget adopted processes that exited (keeping their totals) and, when a scan is due,
    /// adopt new descendants of tracked processes that are outside the job.
    fn track_escaped(&mut self) {
        let exited: Vec<u32> =
            self.adopted.iter().filter(|(_, m)| !is_running(raw(&m.handle))).map(|(&pid, _)| pid).collect();
        for pid in exited {
            if let Some(m) = self.adopted.remove(&pid) {
                self.adopted_done = self.adopted_done.add(Totals::of(&m));
            }
        }
        if self.last_escape_scan.is_some_and(|t| t.elapsed() < ESCAPE_SCAN_INTERVAL) {
            return;
        }
        self.last_escape_scan = Some(Instant::now());
        let Ok(entries) = process_entries() else { return };
        // Repeat so that children of a just-adopted process are found in the same scan.
        loop {
            let candidates: Vec<(u32, u64)> = entries
                .iter()
                .filter(|e| !self.members.contains_key(&e.pid) && !self.adopted.contains_key(&e.pid))
                .filter_map(|e| self.tracked_start(e.parent).map(|start| (e.pid, start)))
                .collect();
            let before = self.adopted.len();
            for (pid, parent_start) in candidates {
                if let Some(m) = self.open_escaped(pid, parent_start) {
                    self.adopted.insert(pid, m);
                }
            }
            if self.adopted.len() == before {
                break;
            }
        }
    }

    /// Creation time of a tracked process.
    fn tracked_start(&self, pid: u32) -> Option<u64> {
        self.members.get(&pid).or_else(|| self.adopted.get(&pid)).map(|m| m.id.start_time)
    }

    fn open_escaped(&self, pid: u32, parent_start: u64) -> Option<Member> {
        let handle = open_tracked(pid)?;
        let start_time = creation_time(raw(&handle)).ok()?;
        // A parent PID names our process only if the child is younger (PIDs are reused).
        let escaped = start_time >= parent_start
            && is_running(raw(&handle))
            && self.job.as_ref().is_none_or(|job| !in_job(raw(&handle), raw(job)));
        if !escaped {
            return None;
        }
        apply_background_priorities(raw(&handle), &self.opts);
        if self.opts.below_normal {
            // Outside the job its priority limit does not apply, so set the class directly.
            // SAFETY: valid process handle; failure (no PROCESS_SET_INFORMATION) is ignored.
            let _ = unsafe { SetPriorityClass(raw(&handle), BELOW_NORMAL_PRIORITY_CLASS) };
        }
        Some(Member { handle, id: ProcId { pid, start_time } })
    }

    /// CPU time of everything that ever ran in the job plus adopted processes, and the peak
    /// commit (job peak plus the adopted processes' own peaks, an upper bound).
    fn accounting(&self) -> Result<Totals> {
        let base = match &self.job {
            Some(job) => job_totals(raw(job))?,
            None => Totals::of_handle(self.root_handle())?,
        };
        Ok(self.adopted.values().map(Totals::of).fold(base.add(self.adopted_done), Totals::add))
    }

    /// GPU counters are optional: when PDH is unavailable the sample reports 0 GPU use.
    fn gpu_usage(&mut self, pids: &HashSet<u32>) -> gpu::ProcessGpuUsage {
        if matches!(self.gpu, GpuState::NotOpened) {
            self.gpu = match ProcessGpuCounters::open() {
                Ok(counters) => GpuState::Open { counters, adapter: gpu::selected_adapter_id() },
                Err(_) => GpuState::Unavailable,
            };
        }
        match &self.gpu {
            GpuState::Open { counters, adapter } => counters.measure(pids, adapter.as_deref()).unwrap_or_default(),
            _ => Default::default(),
        }
    }
}

/// Open a process for sampling, with less access when the full set is refused.
fn open_tracked(pid: u32) -> Option<OwnedHandle> {
    open_process(pid, MEMBER_ACCESS).or_else(|_| open_process(pid, MEMBER_ACCESS_MIN)).ok()
}

fn job_totals(job: HANDLE) -> Result<Totals> {
    // SAFETY: each class is paired with its own information struct.
    let basic: JOBOBJECT_BASIC_ACCOUNTING_INFORMATION = unsafe { query_job(job, JobObjectBasicAccountingInformation) }?;
    // SAFETY: as above.
    let extended: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { query_job(job, JobObjectExtendedLimitInformation) }?;
    let ticks = (basic.TotalUserTime + basic.TotalKernelTime).max(0) as u64;
    Ok(Totals { cpu_ms: ticks / 10_000, peak_commit_bytes: extended.PeakJobMemoryUsed as u64 })
}

/// A new unnamed job object with the priority, affinity and breakaway limits from `opts`.
///
/// Breakaway is off unless `opts.allow_breakaway`: Git Bash (MSYS) checks the job and, when
/// breakaway is allowed, starts every program it runs outside the job, so the job would
/// measure almost nothing. Without it, a program that asks for `CREATE_BREAKAWAY_FROM_JOB`
/// fails to start its child with access denied. With it, such children are followed by the
/// descendant tracking in `sample`. Silent breakaway is never set.
pub(super) fn create_job(opts: &LaunchOptions) -> Result<OwnedHandle> {
    // SAFETY: default security, no name; the returned handle is owned by `job`.
    let job = own(unsafe { CreateJobObjectW(None, PCWSTR::null()) }.context("CreateJobObjectW")?);
    let mut limits = JOBOBJECT_BASIC_LIMIT_INFORMATION::default();
    let mut memory_bytes = 0usize;
    if let Some(mb) = opts.memory_limit_mb {
        limits.LimitFlags |= JOB_OBJECT_LIMIT_JOB_MEMORY;
        memory_bytes = usize::try_from(mb.saturating_mul(1024 * 1024)).unwrap_or(usize::MAX);
    }
    if let Some(n) = opts.active_process_limit {
        limits.LimitFlags |= JOB_OBJECT_LIMIT_ACTIVE_PROCESS;
        limits.ActiveProcessLimit = n.max(1);
    }
    if opts.allow_breakaway {
        limits.LimitFlags |= JOB_OBJECT_LIMIT_BREAKAWAY_OK;
    }
    if opts.below_normal {
        limits.LimitFlags |= JOB_OBJECT_LIMIT_PRIORITY_CLASS;
        limits.PriorityClass = BELOW_NORMAL_PRIORITY_CLASS.0;
    }
    if let Some(mask) = affinity_mask(opts.reserve_threads) {
        limits.LimitFlags |= JOB_OBJECT_LIMIT_AFFINITY;
        limits.Affinity = mask;
    }
    if set_limits(&job, &limits, memory_bytes).is_err() && limits.LimitFlags.0 & JOB_OBJECT_LIMIT_AFFINITY.0 != 0 {
        // An enclosing job may forbid our affinity; the other limits are still worth having.
        limits.LimitFlags = JOB_OBJECT_LIMIT(limits.LimitFlags.0 & !JOB_OBJECT_LIMIT_AFFINITY.0);
        limits.Affinity = 0;
        set_limits(&job, &limits, memory_bytes)?;
    }
    Ok(job)
}

fn runaway_limits(opts: &LaunchOptions) -> bool {
    opts.memory_limit_mb.is_some() || opts.active_process_limit.is_some()
}

/// Make the job report limit hits to a new completion port.
fn watch_limits(job: &OwnedHandle) -> Result<OwnedHandle> {
    // SAFETY: a port that is not bound to a file handle; the returned handle is owned by us.
    let port = own(unsafe { CreateIoCompletionPort(INVALID_HANDLE_VALUE, None, 0, 1) }.context("CreateIoCompletionPort")?);
    let info = JOBOBJECT_ASSOCIATE_COMPLETION_PORT { CompletionKey: std::ptr::null_mut(), CompletionPort: raw(&port) };
    // SAFETY: `info` is a valid JOBOBJECT_ASSOCIATE_COMPLETION_PORT of the size passed.
    unsafe {
        SetInformationJobObject(
            raw(job),
            JobObjectAssociateCompletionPortInformation,
            std::ptr::from_ref(&info).cast(),
            size_of::<JOBOBJECT_ASSOCIATE_COMPLETION_PORT>() as u32,
        )
    }
    .context("SetInformationJobObject(completion port)")?;
    Ok(port)
}

/// The next job message on the port (a `JOB_OBJECT_MSG_*` code), or None when it is empty.
fn next_message(port: HANDLE) -> Option<u32> {
    let (mut code, mut key, mut overlapped) = (0u32, 0usize, std::ptr::null_mut::<OVERLAPPED>());
    // SAFETY: valid port handle and out pointers; a zero timeout never blocks.
    unsafe { GetQueuedCompletionStatus(port, &mut code, &mut key, &mut overlapped, 0) }.ok().map(|()| code)
}

/// Set the limits through the extended structure: the breakaway flag is accepted only there
/// (the basic class rejects it with "invalid parameter"), and so is the memory limit.
fn set_limits(job: &OwnedHandle, limits: &JOBOBJECT_BASIC_LIMIT_INFORMATION, job_memory_bytes: usize) -> Result<()> {
    let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION {
        BasicLimitInformation: *limits,
        JobMemoryLimit: job_memory_bytes,
        ..Default::default()
    };
    // SAFETY: `info` is a valid JOBOBJECT_EXTENDED_LIMIT_INFORMATION of the size passed.
    unsafe {
        SetInformationJobObject(
            raw(job),
            JobObjectExtendedLimitInformation,
            std::ptr::from_ref(&info).cast(),
            size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
        )
    }
    .context("SetInformationJobObject")
}

fn assign(job: &OwnedHandle, process: HANDLE) -> Result<()> {
    // SAFETY: valid job and process handles.
    unsafe { AssignProcessToJobObject(raw(job), process) }.context("AssignProcessToJobObject")
}

/// rigsem's own affinity minus the `reserve` highest-numbered threads, never empty.
/// None when nothing is reserved or the mask cannot be read.
fn affinity_mask(reserve: u32) -> Option<usize> {
    if reserve == 0 {
        return None;
    }
    let (mut process_mask, mut system_mask) = (0usize, 0usize);
    // SAFETY: pseudo handle of the current process and two valid out pointers.
    unsafe { GetProcessAffinityMask(GetCurrentProcess(), &mut process_mask, &mut system_mask) }.ok()?;
    Some(reserve_highest(process_mask, reserve))
}

/// Clear the `reserve` highest set bits of `mask`, keeping at least the lowest one.
fn reserve_highest(mask: usize, reserve: u32) -> usize {
    let keep = mask.count_ones().saturating_sub(reserve).max(1);
    let mut out = 0usize;
    let mut rest = mask;
    for _ in 0..keep {
        let low = rest & rest.wrapping_neg();
        out |= low;
        rest &= !low;
    }
    out
}

fn in_job(process: HANDLE, job: HANDLE) -> bool {
    let mut result = BOOL(0);
    // SAFETY: valid handles and out pointer.
    unsafe { IsProcessInJob(process, Some(job), &mut result) }.is_ok() && result.as_bool()
}

/// Read a fixed-size job information struct.
///
/// # Safety
/// `T` must be the plain-data struct Windows defines for `class`.
unsafe fn query_job<T: Default>(job: HANDLE, class: JOBOBJECTINFOCLASS) -> Result<T> {
    let mut info = T::default();
    // SAFETY: `info` is a writable T of the size passed; the caller pairs T with `class`.
    unsafe { QueryInformationJobObject(Some(job), class, (&raw mut info).cast(), size_of::<T>() as u32, None) }
        .context("QueryInformationJobObject")?;
    Ok(info)
}

/// PIDs currently in the job.
fn job_pids(job: HANDLE) -> Result<Vec<u32>> {
    const HEADER: usize = std::mem::offset_of!(JOBOBJECT_BASIC_PROCESS_ID_LIST, ProcessIdList);
    let header_words = HEADER.div_ceil(size_of::<usize>());
    let mut capacity = 32usize;
    loop {
        let mut buf = vec![0usize; header_words + capacity];
        let bytes = u32::try_from(size_of_val(buf.as_slice())).context("job process list too large")?;
        // SAFETY: `buf` is writable, usize-aligned (the struct's alignment) and `bytes` long.
        let result = unsafe {
            QueryInformationJobObject(Some(job), JobObjectBasicProcessIdList, buf.as_mut_ptr().cast(), bytes, None)
        };
        let more = match result {
            Ok(()) => false,
            Err(e) if e.code() == HRESULT::from_win32(ERROR_MORE_DATA.0) => true,
            Err(e) => return Err(e).context("QueryInformationJobObject(process list)"),
        };
        // SAFETY: the header (two u32 counts) lies at the start of `buf`, which is large enough
        // for the whole struct.
        let list = unsafe { buf.as_ptr().cast::<JOBOBJECT_BASIC_PROCESS_ID_LIST>().read() };
        let listed = (list.NumberOfProcessIdsInList as usize).min(capacity);
        if !more && listed >= list.NumberOfAssignedProcesses as usize {
            return Ok(buf[header_words..header_words + listed].iter().map(|&pid| pid as u32).collect());
        }
        capacity = (list.NumberOfAssignedProcesses as usize + 16).max(capacity * 2);
        anyhow::ensure!(capacity <= 1 << 20, "job process list keeps growing");
    }
}

/// Clean up a child that never ran a single instruction because setup failed before resume.
/// It is terminated (not a job kill: the program never started) and reaped.
fn abandon_suspended(child: &mut RootProcess, process: HANDLE) {
    // SAFETY: valid process handle with PROCESS_TERMINATE access (std and CreateProcess both give all access).
    let _ = unsafe { TerminateProcess(process, 1) };
    match child {
        RootProcess::Std(c) => {
            let _ = c.wait();
        }
        RootProcess::Raw(r) => {
            let _ = process::wait(raw(&r.handle), 5_000);
        }
    }
}

/// The job's root process: a std child, or one started with `CreateProcessW` when the job needs
/// a window hint in its `STARTUPINFO` (std cannot set `wShowWindow`).
enum RootProcess {
    Std(Child),
    Raw(RawChild),
}

struct RawChild {
    handle: OwnedHandle,
    pid: u32,
}

impl RootProcess {
    fn handle(&self) -> HANDLE {
        match self {
            RootProcess::Std(c) => HANDLE(c.as_raw_handle()),
            RootProcess::Raw(r) => raw(&r.handle),
        }
    }

    fn id(&self) -> u32 {
        match self {
            RootProcess::Std(c) => c.id(),
            RootProcess::Raw(r) => r.pid,
        }
    }
}

/// `STARTUPINFO` flags of the root process: the standard handles are always passed on; with
/// `background_windows` the show-window hint is set as well.
fn startup_flags(opts: &LaunchOptions) -> STARTUPINFOW_FLAGS {
    let mut flags = STARTF_USESTDHANDLES.0;
    if opts.background_windows {
        flags |= STARTF_USESHOWWINDOW.0;
    }
    STARTUPINFOW_FLAGS(flags)
}

/// `wShowWindow` of the root process: minimised, not activated. 0 (`SW_HIDE`) when unused; it is
/// ignored without `STARTF_USESHOWWINDOW`.
fn show_window(opts: &LaunchOptions) -> u16 {
    if opts.background_windows { SW_SHOWMINNOACTIVE.0 as u16 } else { 0 }
}

const QUOTE: u16 = b'"' as u16;
const BACKSLASH: u16 = b'\\' as u16;
const SPACE: u16 = b' ' as u16;
const TAB: u16 = b'\t' as u16;

/// The command line std's `Command` builds for `program args` (not a batch file), unit for unit,
/// so a program that reads its raw command line (cmd.exe, MSYS bash) sees no difference: the
/// program is always quoted; an argument is quoted when it is empty or holds a space or tab; a
/// quote is escaped with a backslash and the backslashes before it are doubled; backslashes
/// before a closing quote are doubled. None when anything holds a NUL.
fn command_line(program: &Path, args: &[OsString]) -> Option<Vec<u16>> {
    fn push_arg(out: &mut Vec<u16>, arg: &std::ffi::OsStr) {
        let units: Vec<u16> = arg.encode_wide().collect();
        let quote = units.is_empty() || units.iter().any(|&c| c == SPACE || c == TAB);
        if quote {
            out.push(QUOTE);
        }
        let mut backslashes = 0usize;
        for c in units {
            if c == BACKSLASH {
                backslashes += 1;
            } else {
                if c == QUOTE {
                    out.extend(std::iter::repeat_n(BACKSLASH, backslashes + 1));
                }
                backslashes = 0;
            }
            out.push(c);
        }
        if quote {
            out.extend(std::iter::repeat_n(BACKSLASH, backslashes));
            out.push(QUOTE);
        }
    }
    // Like std: the program is quoted as it is (a Windows path cannot hold a quote).
    let mut line = vec![QUOTE];
    line.extend(program.as_os_str().encode_wide());
    line.push(QUOTE);
    for a in args {
        line.push(SPACE);
        push_arg(&mut line, a);
    }
    if line.contains(&0) {
        return None;
    }
    line.push(0);
    Some(line)
}

/// Whether `CreateProcessW` with `program` as the application name starts the same file that
/// std's `Command::new(program)` does. Batch files do not: std runs them through `cmd.exe` with
/// its own quoting. Nor does a bare file name (std searches PATH for it) or, for a name that
/// does not end in `.exe`, one where std finds `<program>.exe` and runs that instead. rigsem
/// passes a resolved path, so in practice only batch files take the normal launch.
fn same_program_as_std(program: &Path) -> bool {
    let name = program.as_os_str().to_string_lossy();
    // Windows ignores trailing dots and spaces in file names ("x.bat." is x.bat).
    let trimmed = name.trim_end_matches(['.', ' ']);
    let ext = Path::new(trimmed).extension().and_then(|e| e.to_str()).unwrap_or_default().to_ascii_lowercase();
    if ext == "bat" || ext == "cmd" || !name.contains(['\\', '/']) {
        return false;
    }
    if ext != "exe" {
        let mut with_exe = program.as_os_str().to_owned();
        with_exe.push(".exe");
        if Path::new(&with_exe).exists() {
            return false;
        }
    }
    true
}

/// The upper case of one UTF-16 unit where it maps to one unit, to compare variable names
/// without regard to case (as Windows does).
fn upper_unit(u: u16) -> u16 {
    let Some(c) = char::from_u32(u32::from(u)) else { return u };
    let mut up = c.to_uppercase();
    match (up.next(), up.next()) {
        (Some(x), None) => u16::try_from(u32::from(x)).unwrap_or(u),
        _ => u,
    }
}

/// The environment block std builds for a `Command` with `envs`: `base` (our environment) with
/// `extra` set on top, names compared without regard to case and sorted that way, each entry
/// `name=value` NUL-terminated and the block ended by one more NUL. None when a name or value
/// holds a NUL (std refuses those).
fn environment_block(base: impl Iterator<Item = (OsString, OsString)>, extra: &[(OsString, OsString)]) -> Option<Vec<u16>> {
    let mut vars: std::collections::BTreeMap<Vec<u16>, (Vec<u16>, Vec<u16>)> = std::collections::BTreeMap::new();
    for (k, v) in base.chain(extra.iter().cloned()) {
        let name: Vec<u16> = k.encode_wide().collect();
        let value: Vec<u16> = v.encode_wide().collect();
        if name.contains(&0) || value.contains(&0) {
            return None;
        }
        vars.insert(name.iter().copied().map(upper_unit).collect(), (name, value));
    }
    let mut block = Vec::new();
    if vars.is_empty() {
        block.push(0);
    }
    for (name, value) in vars.into_values() {
        block.extend(name);
        block.push(b'=' as u16);
        block.extend(value);
        block.push(0);
    }
    block.push(0);
    Some(block)
}

/// An inheritable copy of one of our standard handles, closed when dropped. Ok(None) when the
/// handle is not set (the child then gets none either, like with std); Err when it cannot be
/// copied (std would fail there too; the caller falls back to std rather than drop the stream).
fn inheritable_std_handle(which: STD_HANDLE) -> Result<Option<OwnedHandle>> {
    // SAFETY: plain FFI; the value is only duplicated, never closed here.
    let Some(h) = unsafe { GetStdHandle(which) }.ok().filter(|h| !h.is_invalid() && !h.0.is_null()) else {
        return Ok(None);
    };
    let mut dup = HANDLE::default();
    // SAFETY: both process handles are our own pseudo handle, `h` is valid, `dup` is a valid out pointer.
    unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(me, h, me, &mut dup, 0, true, DUPLICATE_SAME_ACCESS).context("DuplicateHandle")?;
    }
    Ok(Some(own(dup)))
}

/// Start `program` with `CreateProcessW` so that `STARTUPINFO` can carry `STARTF_USESHOWWINDOW`
/// and `SW_SHOWMINNOACTIVE` (std cannot set `wShowWindow`). Everything else is what std does for
/// the normal launch: the same application name and command line, `flags` (suspended, Below
/// Normal) plus `CREATE_UNICODE_ENVIRONMENT`, inheritable copies of our standard handles (closed
/// here once the child holds its own), handle inheritance on, our working directory, our
/// environment plus `opts.env`, and our console (no new console). Ok(None) means "not
/// applicable, use the normal launch": see `same_program_as_std`, a NUL in an argument or
/// variable, a standard handle that cannot be copied.
fn spawn_background(program: &Path, args: &[OsString], flags: u32, opts: &LaunchOptions) -> Result<Option<RawChild>> {
    if !same_program_as_std(program) {
        return Ok(None);
    }
    let Some(mut line) = command_line(program, args) else { return Ok(None) };
    let application: Vec<u16> = program.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    if application[..application.len() - 1].contains(&0) {
        return Ok(None);
    }
    let environment = if opts.env.is_empty() {
        None
    } else {
        match environment_block(std::env::vars_os(), &opts.env) {
            Some(block) => Some(block),
            None => return Ok(None),
        }
    };
    let (Ok(stdin), Ok(stdout), Ok(stderr)) = (
        inheritable_std_handle(STD_INPUT_HANDLE),
        inheritable_std_handle(STD_OUTPUT_HANDLE),
        inheritable_std_handle(STD_ERROR_HANDLE),
    ) else {
        return Ok(None);
    };
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: startup_flags(opts),
        wShowWindow: show_window(opts),
        hStdInput: stdin.as_ref().map(raw).unwrap_or_default(),
        hStdOutput: stdout.as_ref().map(raw).unwrap_or_default(),
        hStdError: stderr.as_ref().map(raw).unwrap_or_default(),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: `application`, `line` and `environment` are NUL-terminated and outlive the call
    // (CreateProcessW may write into `line`, which is why it is mutable); the environment block
    // is UTF-16 as CREATE_UNICODE_ENVIRONMENT says; `startup` and `info` are valid for the call.
    unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(windows::core::PWSTR(line.as_mut_ptr())),
            None,
            None,
            true,
            PROCESS_CREATION_FLAGS(flags | CREATE_UNICODE_ENVIRONMENT.0),
            environment.as_ref().map(|b| b.as_ptr().cast()),
            PCWSTR::null(),
            &startup,
            &mut info,
        )
    }
    .with_context(|| format!("cannot start {}", program.display()))?;
    drop(own(info.hThread));
    Ok(Some(RawChild { handle: own(info.hProcess), pid: info.dwProcessId }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::{is_alive, resolve_program};
    use windows::Win32::System::JobObjects::{JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK};
    use windows::Win32::System::Threading::{GetPriorityClass, IDLE_PRIORITY_CLASS};

    fn cmd(args: &[&str]) -> (std::path::PathBuf, Vec<OsString>) {
        (resolve_program("cmd").expect("cmd"), args.iter().map(OsString::from).collect())
    }

    fn wait_exit(job: &mut Job) -> i32 {
        job.wait_timeout(Duration::from_secs(30)).unwrap().expect("job did not exit in 30 s")
    }

    /// The window hint is on by default and off on request; the standard handles always travel.
    #[test]
    fn startup_info_carries_the_window_hint_by_default() {
        let on = LaunchOptions::default();
        assert!(on.background_windows);
        assert_eq!(startup_flags(&on).0, STARTF_USESTDHANDLES.0 | STARTF_USESHOWWINDOW.0);
        assert_eq!(show_window(&on), 7, "SW_SHOWMINNOACTIVE");
        let off = LaunchOptions { background_windows: false, ..LaunchOptions::default() };
        assert_eq!(startup_flags(&off).0, STARTF_USESTDHANDLES.0);
        assert_eq!(show_window(&off), 0);
        // Independent of the other options.
        let quiet = LaunchOptions { below_normal: false, ..LaunchOptions::default() };
        assert_eq!(startup_flags(&quiet), startup_flags(&on));
    }

    /// The same text std's `make_command_line` produces.
    #[test]
    fn command_line_quotes_like_std() {
        let line = |program: &str, args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            let mut l = command_line(Path::new(program), &args).unwrap();
            assert_eq!(l.pop(), Some(0));
            String::from_utf16(&l).unwrap()
        };
        assert_eq!(line(r"C:\a\p.exe", &["x", "-y"]), r#""C:\a\p.exe" x -y"#);
        assert_eq!(line(r"C:\Program Files\p.exe", &[]), r#""C:\Program Files\p.exe""#);
        // Quoted only for an empty argument or a space or tab; a quote alone is escaped, not quoted.
        assert_eq!(line("p", &["a b", "", "c\"d", "t\tu"]), "\"p\" \"a b\" \"\" c\\\"d \"t\tu\"");
        // Backslashes only matter in front of a quote, including the closing one.
        assert_eq!(line("p", &[r"C:\dir\", r"C:\my dir\", r#"a\"b"#]), r#""p" C:\dir\ "C:\my dir\\" a\\\"b"#);
        assert_eq!(line("p", &["\u{e7}\u{f6}k \u{1f600}"]), "\"p\" \"\u{e7}\u{f6}k \u{1f600}\"");
        assert!(command_line(Path::new("p"), &[OsString::from("a\0b")]).is_none());
    }

    /// cmd.exe echoes its raw command line, so the two launches must give byte-identical output.
    #[test]
    fn command_line_is_the_one_std_builds() {
        let dir = std::env::temp_dir().join(format!("rigsem-job-cmdline-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let mut outputs = Vec::new();
        for background_windows in [true, false] {
            let out = dir.join(format!("out-{background_windows}.txt"));
            // An even number of quotes in the line, so the redirect is outside any quotes.
            let words = ["/c", "echo", r#"a"b"c"#, "x y", "", r"C:\my dir\", r"tail\", r#"p\"q""#, ">"];
            let (program, mut args) = cmd(&words);
            args.push(out.clone().into_os_string());
            let opts = LaunchOptions { background_windows, ..LaunchOptions::default() };
            let mut job = Job::spawn(&program, &args, &opts).unwrap();
            assert_eq!(matches!(job.child, RootProcess::Raw(_)), background_windows);
            assert_eq!(wait_exit(&mut job), 0);
            outputs.push(std::fs::read(&out).unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(String::from_utf8_lossy(&outputs[0]).starts_with(r#"a\"b\"c "x y" "" "C:\my dir\\" tail\ p\\\"q\""#));
        assert_eq!(outputs[0], outputs[1]);
    }

    #[test]
    fn only_programs_std_would_start_as_given_use_create_process() {
        assert!(!same_program_as_std(Path::new(r"C:\x\npm.CMD")));
        assert!(!same_program_as_std(Path::new(r"C:\x\run.bat")));
        assert!(!same_program_as_std(Path::new(r"C:\x\run.bat. ")));
        assert!(!same_program_as_std(Path::new("run.exe")), "bare names are searched by std");
        assert!(same_program_as_std(Path::new(r"C:\x\run.exe")));
        assert!(same_program_as_std(Path::new(r".\run.EXE")));
        let cmd = resolve_program("cmd").unwrap();
        assert!(same_program_as_std(&cmd));
        // std runs `<name>.exe` when it exists next to a name without the .exe extension.
        let dir = std::env::temp_dir().join(format!("rigsem-job-stdname-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("tool.exe"), b"").unwrap();
        std::fs::write(dir.join("tool"), b"").unwrap();
        std::fs::write(dir.join("other.com"), b"").unwrap();
        let tool = same_program_as_std(&dir.join("tool"));
        let other = same_program_as_std(&dir.join("other.com"));
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!tool);
        assert!(other);
        let opts = LaunchOptions::default();
        assert!(spawn_background(Path::new(r"C:\x\run.bat"), &[], 0, &opts).unwrap().is_none());
    }

    #[test]
    fn environment_block_sets_variables_like_std() {
        let os = |s: &str| OsString::from(s);
        let base =
            vec![(os("Path"), os(r"C:\bin")), (os("=C:"), os(r"C:\x")), (os("rigsem_job"), os("old")), (os("b"), os("2"))];
        let extra = [(os("RIGSEM_JOB"), os("new")), (os("A"), os("\u{fc}"))];
        let block = environment_block(base.into_iter(), &extra).unwrap();
        let text = String::from_utf16(&block).unwrap();
        // Sorted without regard to case; the later name replaces the earlier one of any case.
        assert_eq!(text, "=C:=C:\\x\0A=\u{fc}\0b=2\0Path=C:\\bin\0RIGSEM_JOB=new\0\0");
        assert_eq!(environment_block(std::iter::empty(), &[]).unwrap(), [0, 0]);
        assert!(environment_block(std::iter::empty(), &[(os("X"), os("a\0b"))]).is_none());
    }

    /// Both launches pass `opts.env` on top of the inherited environment, and the
    /// CreateProcessW one also gets the job object, its completion port and Below Normal.
    #[test]
    fn both_launches_pass_the_environment_and_the_job_limits() {
        let words = ["/c", "if", "%RIGSEM_TEST_ENV%==v\u{fc}1", "if", "defined", "SystemRoot", "exit", "7"];
        for background_windows in [true, false] {
            let (program, args) = cmd(&words);
            let opts = LaunchOptions {
                background_windows,
                memory_limit_mb: Some(4096),
                active_process_limit: Some(50),
                env: vec![(OsString::from("RIGSEM_TEST_ENV"), OsString::from("v\u{fc}1"))],
                ..LaunchOptions::default()
            };
            let mut job = Job::spawn(&program, &args, &opts).unwrap();
            assert_eq!(matches!(job.child, RootProcess::Raw(_)), background_windows);
            assert!(job.job.is_some() && job.port.is_some());
            assert_eq!(wait_exit(&mut job), 7, "background_windows = {background_windows}");
            assert_eq!(job.limit_hit(), None);
        }
    }

    /// A console program started through the CreateProcessW path still runs in the job, below
    /// normal, with its exit code and arguments intact, and `kill_tree` ends its whole tree.
    #[test]
    fn background_windows_job_runs_and_is_measured() {
        let (program, args) = cmd(&["/c", "ping -n 2 127.0.0.1 >nul & exit 4"]);
        let mut job = Job::spawn(&program, &args, &LaunchOptions::default()).unwrap();
        assert!(matches!(job.child, RootProcess::Raw(_)), "must use the CreateProcessW path");
        let sample = job.sample(false).unwrap();
        assert!(sample.procs.contains(&job.root()), "{sample:?}");
        assert!(is_alive(&job.root()));
        let h = open_process(job.root().pid, PROCESS_QUERY_LIMITED_INFORMATION).unwrap();
        // SAFETY: valid process handle.
        assert_eq!(unsafe { GetPriorityClass(raw(&h)) }, BELOW_NORMAL_PRIORITY_CLASS.0);
        assert_eq!(wait_exit(&mut job), 4);
        assert!(!is_alive(&job.root()));

        let (program, args) = cmd(&["/c", "ping -n 30 127.0.0.1 >nul"]);
        let mut job = Job::spawn(&program, &args, &LaunchOptions::default()).unwrap();
        assert!(matches!(job.child, RootProcess::Raw(_)));
        let deadline = Instant::now() + Duration::from_secs(5);
        while job.sample(false).unwrap().procs.len() < 2 && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(50));
        }
        job.kill_tree().unwrap();
        assert_eq!(wait_exit(&mut job), 1);
        assert!(job.sample(false).unwrap().procs.is_empty());
    }

    /// A batch file takes the normal launch even with the window hint on.
    #[test]
    fn batch_file_takes_the_normal_launch() {
        let dir = std::env::temp_dir().join(format!("rigsem-job-bat-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let script = dir.join("five.cmd");
        std::fs::write(&script, "@exit /b 5\r\n").unwrap();
        let mut job = Job::spawn(&script, &[], &LaunchOptions::default()).unwrap();
        let std_launch = matches!(job.child, RootProcess::Std(_));
        let code = wait_exit(&mut job);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(std_launch);
        assert_eq!(code, 5);
    }

    #[test]
    fn missing_program_is_an_error_on_both_launches() {
        for background_windows in [true, false] {
            let opts = LaunchOptions { background_windows, ..LaunchOptions::default() };
            assert!(Job::spawn(Path::new(r"C:\no\such\program.exe"), &[], &opts).is_err());
        }
    }

    #[test]
    fn exit_code_is_returned() {
        let (program, args) = cmd(&["/c", "exit 3"]);
        let mut job = Job::spawn(&program, &args, &LaunchOptions::default()).unwrap();
        assert_eq!(wait_exit(&mut job), 3);
        // Cached after the first observation.
        assert_eq!(job.wait_timeout(Duration::ZERO).unwrap(), Some(3));
    }

    #[test]
    fn tree_runs_below_normal_and_is_sampled() {
        // cmd.exe (root) starts ping.exe (grandchild of rigsem), which runs about 6 s,
        // long enough to be sampled when the machine is busy.
        let (program, args) = cmd(&["/c", "ping -n 7 127.0.0.1 >nul"]);
        let mut job = Job::spawn(&program, &args, &LaunchOptions::default()).unwrap();
        assert!(job.job.is_some(), "job object assigned");
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        let sample = loop {
            let s = job.sample(true).unwrap();
            if s.procs.len() >= 2 || std::time::Instant::now() > deadline {
                break s;
            }
            std::thread::sleep(Duration::from_millis(50));
        };
        assert_eq!(sample.procs.len(), 2, "{sample:?}");
        assert!(sample.procs.contains(&job.root()), "{sample:?}");
        assert!(sample.working_set_mb > 0, "{sample:?}");
        assert!(sample.peak_commit_mb > 0, "{sample:?}");
        for p in &sample.procs {
            let h = open_process(p.pid, PROCESS_QUERY_LIMITED_INFORMATION).unwrap();
            // SAFETY: valid process handle.
            let class = unsafe { GetPriorityClass(raw(&h)) };
            assert_eq!(class, BELOW_NORMAL_PRIORITY_CLASS.0, "pid {}", p.pid);
            assert!(is_alive(p));
        }
        assert_eq!(wait_exit(&mut job), 0);
        assert!(!is_alive(&job.root()));
        let after = job.sample(false).unwrap();
        assert!(after.procs.is_empty(), "{after:?}");
    }

    #[test]
    fn normal_priority_when_not_requested() {
        let (program, args) = cmd(&["/c", "ping -n 2 127.0.0.1 >nul"]);
        let opts = LaunchOptions { below_normal: false, ..LaunchOptions::default() };
        // A child inherits Below Normal or Idle from its parent; skip when the test runs that way
        // (some CI runners do).
        // SAFETY: pseudo handle of the current process.
        let own = unsafe { GetPriorityClass(GetCurrentProcess()) };
        if own == BELOW_NORMAL_PRIORITY_CLASS.0 || own == IDLE_PRIORITY_CLASS.0 {
            eprintln!("test process runs at a low priority class; skipping");
            return;
        }
        let mut job = Job::spawn(&program, &args, &opts).unwrap();
        // SAFETY: valid process handle owned by the child.
        let class = unsafe { GetPriorityClass(job.root_handle()) };
        assert_ne!(class, BELOW_NORMAL_PRIORITY_CLASS.0);
        wait_exit(&mut job);
    }

    #[test]
    fn affinity_reserves_threads() {
        let (program, args) = cmd(&["/c", "ping -n 2 127.0.0.1 >nul"]);
        let opts = LaunchOptions { reserve_threads: 2, ..LaunchOptions::default() };
        let mut job = Job::spawn(&program, &args, &opts).unwrap();
        let (mut child_mask, mut system_mask, mut own_mask) = (0usize, 0usize, 0usize);
        // SAFETY: valid handles and out pointers.
        unsafe {
            GetProcessAffinityMask(job.root_handle(), &mut child_mask, &mut system_mask).unwrap();
            GetProcessAffinityMask(GetCurrentProcess(), &mut own_mask, &mut system_mask).unwrap();
        }
        assert_eq!(child_mask, reserve_highest(own_mask, 2));
        if own_mask.count_ones() > 2 {
            assert_eq!(child_mask.count_ones(), own_mask.count_ones() - 2);
        }
        wait_exit(&mut job);
    }

    /// A packaged (Store) program started through its app execution alias runs outside our job
    /// object; it must still be sampled. Skipped when no Store Python alias is installed.
    #[test]
    fn app_execution_alias_is_tracked() {
        let alias = std::env::var_os("LOCALAPPDATA")
            .map(|d| Path::new(&d).join(r"Microsoft\WindowsApps\python3.exe"))
            .filter(|p| std::fs::symlink_metadata(p).is_ok());
        let Some(alias) = alias else {
            eprintln!("no Store Python alias; skipping");
            return;
        };
        // The alias can be a stub that only opens the Store; require a working interpreter.
        let works = std::process::Command::new(&alias)
            .args(["-c", "print(42)"])
            .output()
            .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "42");
        if !works {
            eprintln!("Store Python alias does not run Python; skipping");
            return;
        }
        let args = [OsString::from("-c"), OsString::from("import time; time.sleep(3)")];
        let mut job = Job::spawn(&alias, &args, &LaunchOptions::default()).unwrap();
        std::thread::sleep(Duration::from_millis(700));
        let s = job.sample(false).unwrap();
        assert!(!s.procs.is_empty() && s.working_set_mb > 0, "{s:?}");
        for p in &s.procs {
            let h = open_process(p.pid, PROCESS_QUERY_LIMITED_INFORMATION).unwrap();
            // SAFETY: valid process handle.
            assert_eq!(unsafe { GetPriorityClass(raw(&h)) }, BELOW_NORMAL_PRIORITY_CLASS.0, "pid {}", p.pid);
        }
        assert_eq!(wait_exit(&mut job), 0);
    }

    /// Breakaway only on request, never silent, never kill-on-close.
    #[test]
    fn job_allows_breakaway_only_when_asked() {
        let quiet = LaunchOptions { below_normal: false, ..LaunchOptions::default() };
        for (opts, breakaway) in [
            (LaunchOptions::default(), false),
            (quiet.clone(), false),
            (LaunchOptions { allow_breakaway: true, ..LaunchOptions::default() }, true),
            (LaunchOptions { allow_breakaway: true, ..quiet }, true),
        ] {
            let job = create_job(&opts).unwrap();
            // SAFETY: the class is paired with its own information struct.
            let info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION =
                unsafe { query_job(raw(&job), JobObjectExtendedLimitInformation) }.unwrap();
            let flags = info.BasicLimitInformation.LimitFlags.0;
            assert_eq!(flags & JOB_OBJECT_LIMIT_BREAKAWAY_OK.0 != 0, breakaway, "{opts:?}: {flags:#x}");
            assert_eq!(flags & JOB_OBJECT_LIMIT_PRIORITY_CLASS.0 != 0, opts.below_normal, "{opts:?}: {flags:#x}");
            assert_eq!(flags & JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK.0, 0, "{flags:#x}");
            assert_eq!(flags & JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE.0, 0, "{flags:#x}");
        }
    }

    /// Git Bash forks for a redirect and the forked child runs an sh script (like the pnpm and
    /// npm shims): the script and the program it runs must stay in the job and be measured.
    /// With breakaway allowed, MSYS starts them outside the job and their parent dies at once,
    /// so the job saw about 0 ms of CPU. Skipped without Git Bash.
    #[test]
    fn git_bash_fork_and_shim_stay_in_the_job() {
        let Some(bash) = [r"C:\Program Files\Git\usr\bin\bash.exe", r"C:\Program Files\Git\bin\bash.exe"]
            .into_iter()
            .map(Path::new)
            .find(|p| p.is_file())
        else {
            eprintln!("Git Bash not found; skipping");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rigsem-job-shim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shim = dir.join("shim.sh");
        // powershell.exe is a native program on every Windows. A fixed amount of work (about 2 s
        // of CPU on a Ryzen 5 7500F), so a busy machine makes it slower, not lighter.
        std::fs::write(
            &shim,
            "#!/bin/sh\nexec powershell.exe -NoProfile -NonInteractive -Command \
             '$x = 0; for ($i = 0; $i -lt 1500000; $i++) { $x += $i }'\n",
        )
        .unwrap();
        let fwd = |p: &Path| p.display().to_string().replace('\\', "/");
        let script = format!(" {} > {} 2>&1", fwd(&shim), fwd(&dir.join("log.txt")));
        let args = [OsString::from("-c"), OsString::from(script)];
        let mut job = Job::spawn(bash, &args, &LaunchOptions::default()).unwrap();
        let mut max_procs = 0;
        while job.wait_timeout(Duration::from_millis(250)).unwrap().is_none() {
            max_procs = max_procs.max(job.sample(false).unwrap().procs.len());
        }
        let cpu_ms = job.sample(false).unwrap().cpu_time_ms;
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(job.wait_timeout(Duration::ZERO).unwrap(), Some(0));
        // Escaped, the job measured only the idle bash: about 15-40 ms.
        assert!(cpu_ms >= 500, "job CPU {cpu_ms} ms, up to {max_procs} processes");
    }

    #[test]
    fn reserve_highest_bits() {
        assert_eq!(reserve_highest(0b1111_1111_1111, 2), 0b0011_1111_1111);
        assert_eq!(reserve_highest(0b1010, 1), 0b0010);
        assert_eq!(reserve_highest(0b1, 5), 0b1);
        assert_eq!(reserve_highest(0b1100, 9), 0b0100);
    }

    #[test]
    fn missing_program_is_an_error() {
        let r = Job::spawn(Path::new(r"C:\definitely\missing\rigsem-nope.exe"), &[], &LaunchOptions::default());
        assert!(r.is_err());
    }

    #[test]
    fn mismatched_start_time_is_dead() {
        let me = crate::platform::current_process();
        assert!(is_alive(&me));
        assert!(!is_alive(&ProcId { start_time: me.start_time + 1, ..me }));
        assert!(!is_alive(&ProcId { pid: 0, start_time: 0 }));
    }

    /// Allocates ~2 GiB of CUDA memory for ~10 s and checks the sample sees it.
    /// Needs `RIGSEM_TEST_CUDA_PYTHON` = a python.exe with CUDA-enabled torch.
    #[test]
    #[ignore = "needs a CUDA GPU and RIGSEM_TEST_CUDA_PYTHON"]
    fn gpu_memory_and_utilisation_are_sampled() {
        let Some(python) = std::env::var_os("RIGSEM_TEST_CUDA_PYTHON") else {
            eprintln!("RIGSEM_TEST_CUDA_PYTHON not set; skipping");
            return;
        };
        let script = "import torch,time\n\
                      x=torch.empty(2*1024**3,dtype=torch.uint8,device='cuda')\n\
                      a=torch.randn(4096,4096,device='cuda')\n\
                      t=time.time()\n\
                      while time.time()-t<10:\n    a=a@a; a=a/a.norm(); torch.cuda.synchronize()\n";
        let args = [OsString::from("-c"), OsString::from(script)];
        let mut job = Job::spawn(Path::new(&python), &args, &LaunchOptions::default()).unwrap();
        let (mut peak_vram, mut peak_util, mut peak_shared, mut peak_ws, mut max_procs) = (0u64, 0f32, 0u64, 0u64, 0);
        let started = Instant::now();
        // Cost per call, [without GPU, with GPU], excluding the first call (opens the PDH query).
        let mut cost = [(Duration::ZERO, 0u32); 2];
        let mut n = 0u32;
        while job.wait_timeout(Duration::from_millis(500)).unwrap().is_none() {
            let with_gpu = n.is_multiple_of(2);
            let t = Instant::now();
            let s = job.sample(with_gpu).unwrap();
            if n >= 2 {
                let slot = &mut cost[usize::from(with_gpu)];
                *slot = (slot.0 + t.elapsed(), slot.1 + 1);
            }
            n += 1;
            peak_vram = peak_vram.max(s.vram_dedicated_mb);
            peak_shared = peak_shared.max(s.vram_shared_mb);
            peak_util = peak_util.max(s.gpu_util_percent);
            peak_ws = peak_ws.max(s.working_set_mb);
            max_procs = max_procs.max(s.procs.len());
            for p in &s.procs {
                if let Ok(h) = open_process(p.pid, PROCESS_QUERY_LIMITED_INFORMATION) {
                    // SAFETY: valid process handle.
                    assert_eq!(unsafe { GetPriorityClass(raw(&h)) }, BELOW_NORMAL_PRIORITY_CLASS.0, "pid {}", p.pid);
                }
            }
            assert!(started.elapsed() < Duration::from_secs(60), "python did not finish");
        }
        let mean = |(d, k): (Duration, u32)| d / k.max(1);
        eprintln!(
            "gpu test: peak dedicated {peak_vram} MiB, shared {peak_shared} MiB, util {peak_util:.0} %, \
             working set {peak_ws} MiB, up to {max_procs} processes; sample cost {:?} (cpu/ram), {:?} (with gpu)",
            mean(cost[0]),
            mean(cost[1])
        );
        assert_eq!(job.wait_timeout(Duration::ZERO).unwrap(), Some(0));
        assert!(peak_vram >= 2048, "peak dedicated {peak_vram} MiB");
        assert!(peak_util >= 30.0, "peak util {peak_util}");
    }

    /// A program for the limit tests below: this test binary, run with the filter `hog_helper`
    /// plus a `hog=<MiB>` word (libtest takes extra words as filters that match nothing). Run
    /// as an ordinary test it does nothing. With the word it commits and touches that much
    /// memory in 10 MiB steps, then idles, like a leak that never ends.
    #[test]
    fn hog_helper() {
        let Some(mb) = std::env::args().find_map(|a| a.strip_prefix("hog=").and_then(|n| n.parse::<usize>().ok())) else {
            return;
        };
        let mut chunks: Vec<Vec<u8>> = Vec::new();
        for _ in 0..mb / 10 {
            chunks.push(vec![1u8; 10 << 20]);
        }
        std::thread::sleep(Duration::from_secs(60));
        drop(chunks);
    }

    fn helper(mb: usize) -> (std::path::PathBuf, Vec<OsString>) {
        let args = ["--exact", "platform::windows::job::tests::hog_helper", &format!("hog={mb}")];
        (std::env::current_exe().unwrap(), args.iter().map(OsString::from).collect())
    }

    #[test]
    fn memory_limit_stops_a_job_that_commits_too_much() {
        let (program, args) = helper(600);
        let opts = LaunchOptions { memory_limit_mb: Some(200), ..LaunchOptions::default() };
        let mut job = Job::spawn(&program, &args, &opts).unwrap();
        let started = Instant::now();
        let code = wait_exit(&mut job);
        assert_eq!(job.limit_hit(), Some(LimitKind::Memory));
        assert!(started.elapsed() < Duration::from_secs(25), "stopped by the limit, not by the 60 s idle");
        let after = job.sample(false).unwrap();
        assert!(after.procs.is_empty(), "{after:?}");
        assert!(after.peak_commit_mb <= 201, "{after:?}");
        eprintln!("memory limit: exit code {code}, peak commit {} MiB", after.peak_commit_mb);
    }

    #[test]
    fn memory_below_the_limit_is_left_alone() {
        let (program, args) = helper(40);
        let opts = LaunchOptions { memory_limit_mb: Some(400), ..LaunchOptions::default() };
        let mut job = Job::spawn(&program, &args, &opts).unwrap();
        // Idle for 60 s once the 40 MiB are committed: it must not be stopped meanwhile.
        assert_eq!(job.wait_timeout(Duration::from_secs(4)).unwrap(), None);
        assert_eq!(job.limit_hit(), None);
        // SAFETY: valid job handle; ends the idle helper (a test cleanup, not a limit).
        unsafe { TerminateJobObject(raw(job.job.as_ref().unwrap()), 1) }.unwrap();
        wait_exit(&mut job);
        assert_eq!(job.limit_hit(), None);
    }

    #[test]
    fn process_limit_stops_a_job_that_starts_too_many_processes() {
        // cmd.exe plus five pings, each running 20 s: the limit of 3 is passed at the third ping.
        let ping = "start /b ping -n 20 127.0.0.1 >nul";
        let script = format!("{ping} & {ping} & {ping} & {ping} & ping -n 20 127.0.0.1 >nul");
        let (program, args) = cmd(&["/c", &script]);
        let opts = LaunchOptions { active_process_limit: Some(3), ..LaunchOptions::default() };
        let mut job = Job::spawn(&program, &args, &opts).unwrap();
        let started = Instant::now();
        // cmd.exe may give up on its own ("start" fails, exit 1) before the job is ended.
        wait_exit(&mut job);
        assert_eq!(job.limit_hit(), Some(LimitKind::Processes));
        assert!(started.elapsed() < Duration::from_secs(15));
        assert!(job.sample(false).unwrap().procs.is_empty());
    }

    /// `kill_tree` (maximum run time) and a runaway limit: the one that fired first is reported.
    #[test]
    fn kill_tree_reports_a_limit_hit_that_came_first_and_ignores_later_ones() {
        // The limit fires while nobody reads the port; the deadline comes after it.
        let (program, args) = helper(600);
        let opts = LaunchOptions { memory_limit_mb: Some(200), ..LaunchOptions::default() };
        let mut job = Job::spawn(&program, &args, &opts).unwrap();
        let queued = Instant::now();
        while job.port.as_ref().is_some_and(|p| next_message_peek(raw(p)).is_none()) {
            assert!(queued.elapsed() < Duration::from_secs(20), "no limit message");
            std::thread::sleep(Duration::from_millis(50));
        }
        job.kill_tree().unwrap();
        wait_exit(&mut job);
        assert_eq!(job.limit_hit(), Some(LimitKind::Memory));

        // The deadline comes first: nothing on the port afterwards counts as a limit hit.
        let (program, args) = helper(40);
        let opts = LaunchOptions { memory_limit_mb: Some(400), ..LaunchOptions::default() };
        let mut job = Job::spawn(&program, &args, &opts).unwrap();
        assert_eq!(job.wait_timeout(Duration::from_secs(2)).unwrap(), None);
        job.kill_tree().unwrap();
        assert!(job.port.is_none());
        wait_exit(&mut job);
        assert_eq!(job.limit_hit(), None);
    }

    /// Whether a limit message is waiting, without taking it off the port for good: a message
    /// that is not a limit hit is dropped, one that is goes back for `poll_limits`.
    fn next_message_peek(port: HANDLE) -> Option<u32> {
        loop {
            let code = next_message(port)?;
            if code == MSG_JOB_MEMORY_LIMIT || code == MSG_ACTIVE_PROCESS_LIMIT {
                // SAFETY: valid port handle; posts the same code back with no overlapped data.
                unsafe {
                    windows::Win32::System::IO::PostQueuedCompletionStatus(port, code, 0, None).unwrap();
                }
                return Some(code);
            }
        }
    }

    #[test]
    fn no_limits_means_no_port_and_no_hit() {
        let (program, args) = cmd(&["/c", "exit 0"]);
        let mut job = Job::spawn(&program, &args, &LaunchOptions::default()).unwrap();
        assert!(job.port.is_none());
        wait_exit(&mut job);
        assert_eq!(job.limit_hit(), None);
    }
}
