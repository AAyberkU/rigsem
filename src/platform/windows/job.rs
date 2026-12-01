//! A job: one child process tree inside a job object, with soft background priorities.
//!
//! The job object only carries a Below Normal priority-class limit and, optionally, an
//! affinity limit. It never sets kill-on-close, silent breakaway, memory, CPU-rate or
//! process-count limits: closing rigsem (or this handle) leaves the job running.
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
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, OwnedHandle};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Child, Command};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_MORE_DATA, HANDLE};
use windows::Win32::System::Console::{GetStdHandle, STD_ERROR_HANDLE, STD_HANDLE, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE};
use windows::Win32::System::JobObjects::{
    AssignProcessToJobObject, CreateJobObjectW, IsProcessInJob, JOB_OBJECT_LIMIT, JOB_OBJECT_LIMIT_AFFINITY,
    JOB_OBJECT_LIMIT_BREAKAWAY_OK, JOB_OBJECT_LIMIT_PRIORITY_CLASS, JOBOBJECT_BASIC_ACCOUNTING_INFORMATION,
    JOBOBJECT_BASIC_LIMIT_INFORMATION, JOBOBJECT_BASIC_PROCESS_ID_LIST, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
    JOBOBJECTINFOCLASS, JobObjectBasicAccountingInformation, JobObjectBasicProcessIdList, JobObjectExtendedLimitInformation,
    QueryInformationJobObject, SetInformationJobObject,
};
use windows::Win32::System::Threading::{
    BELOW_NORMAL_PRIORITY_CLASS, CREATE_SUSPENDED, CreateProcessW, GetCurrentProcess, GetExitCodeProcess,
    GetProcessAffinityMask, PROCESS_ACCESS_RIGHTS, PROCESS_CREATION_FLAGS, PROCESS_INFORMATION,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SET_INFORMATION, PROCESS_SYNCHRONIZE, PROCESS_VM_READ, STARTF_USESHOWWINDOW,
    STARTF_USESTDHANDLES, STARTUPINFOW, STARTUPINFOW_FLAGS, SetPriorityClass, TerminateProcess,
};
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWMINNOACTIVE;
use windows::core::{BOOL, HRESULT, PCWSTR};

/// How often sampling looks for descendants that escaped the job object.
const ESCAPE_SCAN_INTERVAL: Duration = Duration::from_secs(2);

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
        let mut child = match opts.background_windows.then(|| spawn_background(program, args, flags)) {
            Some(Ok(Some(raw))) => RootProcess::Raw(raw),
            // Not applicable (a batch file, an argument with a NUL) or the call failed: the
            // normal launch below still works, only without the window hint.
            _ => RootProcess::Std(
                Command::new(program)
                    .args(args)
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

/// A command line in the form the MSVC runtime (and std) parse back into the same arguments.
/// None when an argument holds a NUL.
fn command_line(program: &Path, args: &[OsString]) -> Option<Vec<u16>> {
    const QUOTE: u16 = b'"' as u16;
    const BACKSLASH: u16 = b'\\' as u16;
    fn push_arg(out: &mut Vec<u16>, arg: &std::ffi::OsStr) {
        let units: Vec<u16> = arg.encode_wide().collect();
        let quote = units.is_empty() || units.iter().any(|&c| c == b' ' as u16 || c == b'\t' as u16 || c == QUOTE);
        if !quote {
            out.extend(units);
            return;
        }
        out.push(QUOTE);
        let mut backslashes = 0usize;
        for c in units {
            if c == BACKSLASH {
                backslashes += 1;
                continue;
            }
            // Backslashes before a quote are doubled and the quote is escaped.
            let n = if c == QUOTE { backslashes * 2 + 1 } else { backslashes };
            out.extend(std::iter::repeat_n(BACKSLASH, n));
            backslashes = 0;
            out.push(c);
        }
        // Backslashes before the closing quote are doubled.
        out.extend(std::iter::repeat_n(BACKSLASH, backslashes * 2));
        out.push(QUOTE);
    }
    let mut line = Vec::new();
    push_arg(&mut line, program.as_os_str());
    // The program is always quoted, so a path with spaces cannot be split.
    if line.first() != Some(&QUOTE) {
        line.insert(0, QUOTE);
        line.push(QUOTE);
    }
    for a in args {
        line.push(b' ' as u16);
        push_arg(&mut line, a);
    }
    if line.contains(&0) {
        return None;
    }
    line.push(0);
    Some(line)
}

fn is_batch_file(program: &Path) -> bool {
    program
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("bat") || e.eq_ignore_ascii_case("cmd"))
}

/// An inheritable copy of one of our standard handles, closed when dropped; None when the
/// handle is not set (the child then gets none either, like with std).
fn inheritable_std_handle(which: STD_HANDLE) -> Option<OwnedHandle> {
    // SAFETY: plain FFI; the value is only duplicated, never closed here.
    let h = unsafe { GetStdHandle(which) }.ok().filter(|h| !h.is_invalid() && !h.0.is_null())?;
    let mut dup = HANDLE::default();
    // SAFETY: both process handles are our own pseudo handle, `h` is valid, `dup` is a valid out pointer.
    unsafe {
        let me = GetCurrentProcess();
        DuplicateHandle(me, h, me, &mut dup, 0, true, DUPLICATE_SAME_ACCESS).ok()?;
    }
    Some(own(dup))
}

/// Start `program` suspended with `CreateProcessW` so that `STARTUPINFO` can carry
/// `STARTF_USESHOWWINDOW` and `SW_SHOWMINNOACTIVE`. Stdio, working directory and environment are
/// inherited exactly like with std, and the console is shared (no new console), so console
/// programs behave the same. Ok(None) means "not applicable, use the normal launch": batch files
/// (std runs those through `cmd.exe` with its own quoting) and arguments that cannot be quoted.
fn spawn_background(program: &Path, args: &[OsString], flags: u32) -> Result<Option<RawChild>> {
    let opts = LaunchOptions { background_windows: true, ..LaunchOptions::default() };
    if is_batch_file(program) {
        return Ok(None);
    }
    let Some(mut line) = command_line(program, args) else { return Ok(None) };
    let application: Vec<u16> = program.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
    if application[..application.len() - 1].contains(&0) {
        return Ok(None);
    }
    let stdin = inheritable_std_handle(STD_INPUT_HANDLE);
    let stdout = inheritable_std_handle(STD_OUTPUT_HANDLE);
    let stderr = inheritable_std_handle(STD_ERROR_HANDLE);
    let startup = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        dwFlags: startup_flags(&opts),
        wShowWindow: show_window(&opts),
        hStdInput: stdin.as_ref().map(raw).unwrap_or_default(),
        hStdOutput: stdout.as_ref().map(raw).unwrap_or_default(),
        hStdError: stderr.as_ref().map(raw).unwrap_or_default(),
        ..Default::default()
    };
    let mut info = PROCESS_INFORMATION::default();
    // SAFETY: `application` and `line` are NUL-terminated and outlive the call (CreateProcessW may
    // write into `line`, which is why it is mutable); `startup` and `info` are valid for the call.
    unsafe {
        CreateProcessW(
            PCWSTR(application.as_ptr()),
            Some(windows::core::PWSTR(line.as_mut_ptr())),
            None,
            None,
            true,
            PROCESS_CREATION_FLAGS(flags),
            None,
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

    /// The window hint is only set when asked for, and the standard handles always travel.
    #[test]
    fn startup_info_carries_the_window_hint_only_on_request() {
        let off = LaunchOptions::default();
        assert_eq!(startup_flags(&off).0, STARTF_USESTDHANDLES.0);
        assert_eq!(show_window(&off), 0);
        let on = LaunchOptions { background_windows: true, ..LaunchOptions::default() };
        assert_eq!(startup_flags(&on).0, STARTF_USESTDHANDLES.0 | STARTF_USESHOWWINDOW.0);
        assert_eq!(show_window(&on), 7, "SW_SHOWMINNOACTIVE");
        // Independent of the other options.
        let quiet = LaunchOptions { below_normal: false, background_windows: true, ..LaunchOptions::default() };
        assert_eq!(startup_flags(&quiet), startup_flags(&on));
    }

    #[test]
    fn command_line_quotes_like_the_runtime_expects() {
        let line = |program: &str, args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            let mut l = command_line(Path::new(program), &args).unwrap();
            assert_eq!(l.pop(), Some(0));
            String::from_utf16(&l).unwrap()
        };
        assert_eq!(line(r"C:\a\p.exe", &["x", "-y"]), r#""C:\a\p.exe" x -y"#);
        assert_eq!(line(r"C:\Program Files\p.exe", &[]), r#""C:\Program Files\p.exe""#);
        assert_eq!(line("p", &["a b", "", "c\"d"]), r#""p" "a b" "" "c\"d""#);
        // Backslashes only matter in front of a quote.
        assert_eq!(line("p", &[r"C:\dir\", r"C:\my dir\", r#"a\"b"#]), r#""p" C:\dir\ "C:\my dir\\" "a\\\"b""#);
        assert!(command_line(Path::new("p"), &[OsString::from("a\0b")]).is_none());
    }

    #[test]
    fn batch_files_use_the_normal_launch() {
        assert!(is_batch_file(Path::new(r"C:\x\npm.CMD")));
        assert!(is_batch_file(Path::new("run.bat")));
        assert!(!is_batch_file(Path::new("run.exe")));
        assert!(!is_batch_file(Path::new("run")));
        assert!(spawn_background(Path::new("run.bat"), &[], 0).unwrap().is_none());
    }

    /// A console program started through the CreateProcessW path still runs in the job, below
    /// normal, with its exit code and arguments intact.
    #[test]
    fn background_windows_job_runs_and_is_measured() {
        let (program, args) = cmd(&["/c", "ping -n 2 127.0.0.1 >nul & exit 4"]);
        let opts = LaunchOptions { background_windows: true, ..LaunchOptions::default() };
        let mut job = Job::spawn(&program, &args, &opts).unwrap();
        assert!(matches!(job.child, RootProcess::Raw(_)), "must use the CreateProcessW path");
        let sample = job.sample(false).unwrap();
        assert!(sample.procs.contains(&job.root()), "{sample:?}");
        assert!(is_alive(&job.root()));
        let h = open_process(job.root().pid, PROCESS_QUERY_LIMITED_INFORMATION).unwrap();
        // SAFETY: valid process handle.
        assert_eq!(unsafe { GetPriorityClass(raw(&h)) }, BELOW_NORMAL_PRIORITY_CLASS.0);
        assert_eq!(wait_exit(&mut job), 4);
        assert!(!is_alive(&job.root()));
    }

    #[test]
    fn missing_program_with_background_windows_is_an_error() {
        let opts = LaunchOptions { background_windows: true, ..LaunchOptions::default() };
        assert!(Job::spawn(Path::new(r"C:\no\such\program.exe"), &[], &opts).is_err());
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
