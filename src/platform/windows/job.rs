//! A job: one child process tree inside a job object, with soft background priorities.
//!
//! The job object only carries a Below Normal priority-class limit and, optionally, an
//! affinity limit. It never sets kill-on-close, silent breakaway, memory, CPU-rate or
//! process-count limits: closing rigsem (or this handle) leaves the job running. The one thing
//! that ends a job is `kill_tree` (`TerminateJobObject`) at its maximum run time
//! (`rigsem run --max-time`).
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
use crate::types::{JobSample, ProcId};
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{ERROR_MORE_DATA, HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_AFFINITY,
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_PRIORITY_CLASS, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_BASIC_LIMIT_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOBOBJECTINFOCLASS, JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject, TerminateJobObject,
};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_SUSPENDED, GetCurrentProcess, GetExitCodeProcess, GetProcessAffinityMask,
    PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SYNCHRONIZE,
    PROCESS_TERMINATE, PROCESS_VM_READ, SetPriorityClass, TerminateProcess,
};
use windows::core::{BOOL, HRESULT, PCWSTR};

/// How often sampling looks for descendants that escaped the job object.
const ESCAPE_SCAN_INTERVAL: Duration = Duration::from_secs(2);

const MEMBER_ACCESS: PROCESS_ACCESS_RIGHTS = PROCESS_ACCESS_RIGHTS(
    PROCESS_QUERY_LIMITED_INFORMATION.0 | PROCESS_SYNCHRONIZE.0 | PROCESS_VM_READ.0 | PROCESS_SET_INFORMATION.0,
);
const MEMBER_ACCESS_MIN: PROCESS_ACCESS_RIGHTS =
    PROCESS_ACCESS_RIGHTS(PROCESS_QUERY_LIMITED_INFORMATION.0 | PROCESS_SYNCHRONIZE.0);

pub struct Job {
    child: Child,
    root: ProcId,
    /// None when the job object could not be created or assigned; sampling then covers the root.
    job: Option<OwnedHandle>,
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
        let mut child = Command::new(program)
            .args(args)
            .envs(opts.env.iter().map(|(k, v)| (k, v)))
            .creation_flags(flags)
            .spawn()
            .with_context(|| format!("cannot start {}", program.display()))?;
        let process = HANDLE(child.as_raw_handle());

        // Everything that can fail happens while the child is still suspended, so a failure
        // leaves no half-started process behind.
        let started = creation_time(process).and_then(|start_time| {
            let job = create_job(opts).ok().filter(|job| assign(job, process).is_ok());
            apply_background_priorities(process, opts);
            process::resume(process)?;
            Ok((start_time, job))
        });
        let (start_time, job) = match started {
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
        let ms = u32::try_from(timeout.as_millis()).unwrap_or(u32::MAX).min(u32::MAX - 1);
        let process = self.root_handle();
        if !process::wait(process, ms)? {
            return Ok(None);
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
    /// by one. Used only at a job's maximum run time.
    pub fn kill_tree(&mut self) -> Result<()> {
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
                // SAFETY: valid process handle with PROCESS_TERMINATE access (std opens children with all access).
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

    fn root_handle(&self) -> HANDLE {
        HANDLE(self.child.as_raw_handle())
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
    if set_basic_limits(&job, &limits).is_err() && limits.LimitFlags.0 & JOB_OBJECT_LIMIT_AFFINITY.0 != 0 {
        // An enclosing job may forbid our affinity; the other limits are still worth having.
        limits.LimitFlags = JOB_OBJECT_LIMIT(limits.LimitFlags.0 & !JOB_OBJECT_LIMIT_AFFINITY.0);
        limits.Affinity = 0;
        set_basic_limits(&job, &limits)?;
    }
    Ok(job)
}

/// Set the basic limits through the extended structure: the breakaway flag is accepted only
/// there (the basic class rejects it with "invalid parameter").
fn set_basic_limits(job: &OwnedHandle, limits: &JOBOBJECT_BASIC_LIMIT_INFORMATION) -> Result<()> {
    let info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION { BasicLimitInformation: *limits, ..Default::default() };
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
fn abandon_suspended(child: &mut Child, process: HANDLE) {
    // SAFETY: valid process handle with PROCESS_TERMINATE access (std opens children with all access).
    let _ = unsafe { TerminateProcess(process, 1) };
    let _ = child.wait();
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
}
