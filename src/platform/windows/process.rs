//! Process handles, identity (PID + creation time), background priorities and Ctrl+C.

use super::super::LaunchOptions;
use crate::types::ProcId;
use anyhow::{Context, Result, bail};
use std::ffi::c_void;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::sync::OnceLock;
use windows::Win32::Foundation::{
    ERROR_ACCESS_DENIED, ERROR_NO_MORE_FILES, FILETIME, HANDLE, NTSTATUS, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Console::{CTRL_BREAK_EVENT, CTRL_C_EVENT, SetConsoleCtrlHandler};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::System::ProcessStatus::{GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetProcessTimes, MEMORY_PRIORITY_INFORMATION, MEMORY_PRIORITY_LOW, OpenProcess,
    PROCESS_ACCESS_RIGHTS, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_SYNCHRONIZE, ProcessMemoryPriority,
    SetProcessInformation, WaitForSingleObject,
};
use windows::core::HRESULT;

// ntdll exports that the windows crate does not wrap (NtResumeProcess) or that need the
// undocumented-but-stable I/O priority class. `link!` emits raw-dylib imports, so no import
// library is needed.
mod nt {
    use windows::Win32::Foundation::{HANDLE, NTSTATUS};
    use windows::Win32::System::SystemInformation::OSVERSIONINFOW;
    windows::core::link!("ntdll.dll" "system" fn NtResumeProcess(process: HANDLE) -> NTSTATUS);
    windows::core::link!("ntdll.dll" "system" fn NtSetInformationProcess(
        process: HANDLE,
        class: u32,
        info: *const core::ffi::c_void,
        length: u32
    ) -> NTSTATUS);
    windows::core::link!("ntdll.dll" "system" fn RtlGetVersion(info: *mut OSVERSIONINFOW) -> NTSTATUS);
}

/// `PROCESSINFOCLASS::ProcessIoPriority`.
const PROCESS_IO_PRIORITY: u32 = 33;
/// `IO_PRIORITY_HINT::IoPriorityVeryLow`.
const IO_PRIORITY_VERY_LOW: u32 = 0;

/// Borrow an owned handle as the windows crate's `HANDLE`.
pub(super) fn raw(h: &OwnedHandle) -> HANDLE {
    HANDLE(h.as_raw_handle())
}

/// Take ownership of a handle a Win32 call just returned.
pub(super) fn own(h: HANDLE) -> OwnedHandle {
    // SAFETY: callers pass a freshly created, valid handle that nothing else owns or closes.
    unsafe { OwnedHandle::from_raw_handle(h.0) }
}

pub(super) fn open_process(pid: u32, access: PROCESS_ACCESS_RIGHTS) -> windows::core::Result<OwnedHandle> {
    // SAFETY: plain FFI call; a returned handle is valid and owned by us.
    unsafe { OpenProcess(access, false, pid) }.map(own)
}

pub(super) fn is_access_denied(e: &windows::core::Error) -> bool {
    e.code() == HRESULT::from_win32(ERROR_ACCESS_DENIED.0)
}

fn filetime_u64(t: FILETIME) -> u64 {
    (u64::from(t.dwHighDateTime) << 32) | u64::from(t.dwLowDateTime)
}

/// Creation time and total CPU time (user + kernel, 100 ns ticks) of a process.
fn times(h: HANDLE) -> Result<(u64, u64)> {
    let (mut created, mut exited, mut kernel, mut user) = Default::default();
    // SAFETY: all four out pointers are valid FILETIMEs on the stack.
    unsafe { GetProcessTimes(h, &mut created, &mut exited, &mut kernel, &mut user) }.context("GetProcessTimes")?;
    Ok((filetime_u64(created), filetime_u64(kernel) + filetime_u64(user)))
}

pub(super) fn creation_time(h: HANDLE) -> Result<u64> {
    times(h).map(|(created, _)| created)
}

/// CPU time of one process in milliseconds.
pub(super) fn cpu_time_ms(h: HANDLE) -> Result<u64> {
    times(h).map(|(_, cpu)| cpu / 10_000)
}

pub(super) fn memory_counters(h: HANDLE) -> Result<PROCESS_MEMORY_COUNTERS> {
    let mut pmc = PROCESS_MEMORY_COUNTERS { cb: size_of::<PROCESS_MEMORY_COUNTERS>() as u32, ..Default::default() };
    // SAFETY: `pmc` is a valid, writable PROCESS_MEMORY_COUNTERS of the size passed.
    unsafe { GetProcessMemoryInfo(h, &mut pmc, pmc.cb) }.context("GetProcessMemoryInfo")?;
    Ok(pmc)
}

/// True while the process behind `h` (opened with SYNCHRONIZE) has not exited.
pub(super) fn is_running(h: HANDLE) -> bool {
    // SAFETY: plain FFI call on a valid handle; a zero timeout never blocks.
    let event = unsafe { WaitForSingleObject(h, 0) };
    event == WAIT_TIMEOUT
}

/// Apply the soft background priorities in `opts` to one process. Failures are ignored: a
/// process we may not adjust still runs, just at normal memory or I/O priority.
pub(super) fn apply_background_priorities(h: HANDLE, opts: &LaunchOptions) {
    if opts.low_memory_priority {
        let info = MEMORY_PRIORITY_INFORMATION { MemoryPriority: MEMORY_PRIORITY_LOW };
        // SAFETY: `info` is a valid MEMORY_PRIORITY_INFORMATION and the size matches it.
        let _ = unsafe {
            SetProcessInformation(
                h,
                ProcessMemoryPriority,
                (&raw const info).cast::<c_void>(),
                size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
            )
        };
    }
    if opts.low_io_priority {
        let priority = IO_PRIORITY_VERY_LOW;
        // SAFETY: ProcessIoPriority takes a ULONG; `priority` is one and lives across the call.
        let _ = unsafe {
            nt::NtSetInformationProcess(h, PROCESS_IO_PRIORITY, (&raw const priority).cast(), size_of::<u32>() as u32)
        };
    }
}

/// Resume every thread of a process started with CREATE_SUSPENDED.
pub(super) fn resume(h: HANDLE) -> Result<()> {
    // SAFETY: plain FFI call on a valid process handle with PROCESS_SUSPEND_RESUME access.
    let status: NTSTATUS = unsafe { nt::NtResumeProcess(h) };
    if status.is_err() {
        bail!("NtResumeProcess failed: 0x{:08x}", status.0);
    }
    Ok(())
}

/// Windows version as (major, minor, build), as the kernel reports it (no manifest lies).
pub(super) fn os_version() -> Option<(u32, u32, u32)> {
    let mut info = OSVERSIONINFOW { dwOSVersionInfoSize: size_of::<OSVERSIONINFOW>() as u32, ..Default::default() };
    // SAFETY: `info` is a valid OSVERSIONINFOW with its size field set.
    let status = unsafe { nt::RtlGetVersion(&mut info) };
    status.is_ok().then_some((info.dwMajorVersion, info.dwMinorVersion, info.dwBuildNumber))
}

/// One row of a Toolhelp process snapshot.
pub(super) struct ProcessEntry {
    pub pid: u32,
    pub parent: u32,
    pub image: String,
}

/// Every running process, from one Toolhelp snapshot (about 3 ms for 250 processes).
pub(super) fn process_entries() -> Result<Vec<ProcessEntry>> {
    // SAFETY: plain FFI call; the returned snapshot handle is owned by `snap`.
    let snap = own(unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) }.context("CreateToolhelp32Snapshot")?);
    let mut entry = PROCESSENTRY32W { dwSize: size_of::<PROCESSENTRY32W>() as u32, ..Default::default() };
    let mut out = Vec::new();
    // SAFETY: `entry` is a valid PROCESSENTRY32W with dwSize set; `snap` is a live snapshot.
    let mut next = unsafe { Process32FirstW(raw(&snap), &mut entry) };
    loop {
        match next {
            Ok(()) => out.push(ProcessEntry {
                pid: entry.th32ProcessID,
                parent: entry.th32ParentProcessID,
                image: wide_to_string(&entry.szExeFile),
            }),
            Err(e) if e.code() == HRESULT::from_win32(ERROR_NO_MORE_FILES.0) => return Ok(out),
            Err(e) => return Err(e).context("Process32NextW"),
        }
        // SAFETY: as above.
        next = unsafe { Process32NextW(raw(&snap), &mut entry) };
    }
}

/// A NUL-terminated UTF-16 buffer as a String.
pub(super) fn wide_to_string(w: &[u16]) -> String {
    let len = w.iter().position(|&c| c == 0).unwrap_or(w.len());
    String::from_utf16_lossy(&w[..len])
}

pub fn current_process() -> ProcId {
    static CURRENT: OnceLock<ProcId> = OnceLock::new();
    *CURRENT.get_or_init(|| {
        // SAFETY: GetCurrentProcess returns a pseudo handle that needs no closing.
        let h = unsafe { GetCurrentProcess() };
        ProcId { pid: std::process::id(), start_time: creation_time(h).unwrap_or(0) }
    })
}

/// True when the process exists, has not exited and was created at `p.start_time`.
/// Never panics. A process we may not open (access denied) counts as alive, because only a
/// live process can refuse access.
pub fn is_alive(p: &ProcId) -> bool {
    let h = match open_process(p.pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE) {
        Ok(h) => h,
        Err(e) => return is_access_denied(&e),
    };
    if !is_running(raw(&h)) {
        return false;
    }
    // A creation time we cannot read cannot prove PID reuse; prefer keeping the lease.
    creation_time(raw(&h)).map_or(true, |t| t == p.start_time)
}

/// This process's live parent chain from one Toolhelp snapshot, nearest first: see
/// `platform::parent_chain`. Windows keeps a parent PID after the parent exits and may reuse it,
/// so the chain ends at a parent that has exited, cannot be opened or was created after its child.
pub fn ancestors() -> Vec<ProcId> {
    let Ok(entries) = process_entries() else { return Vec::new() };
    let parents: std::collections::HashMap<u32, u32> = entries.iter().map(|e| (e.pid, e.parent)).collect();
    let parent = |c: &ProcId| {
        let pid = *parents.get(&c.pid)?;
        let h = open_process(pid, PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_SYNCHRONIZE).ok()?;
        let start_time = creation_time(raw(&h)).ok()?;
        (is_running(raw(&h)) && (c.start_time == 0 || start_time <= c.start_time)).then_some(ProcId { pid, start_time })
    };
    super::super::parent_chain(current_process(), parent)
}

/// Survive Ctrl+C and Ctrl+Break in rigsem itself while the job decides for itself: the child
/// shares the console, so it gets the same event; rigsem keeps waiting for it, records the run
/// and exits with its exit code.
///
/// A handler routine is used instead of `SetConsoleCtrlHandler(NULL, TRUE)`: that ignore flag
/// is inherited by child processes, so the job could no longer be stopped with Ctrl+C.
pub fn ignore_ctrl_c() {
    // SAFETY: registers a plain `extern "system"` function that touches no state.
    let _ = unsafe { SetConsoleCtrlHandler(Some(keep_waiting), true) };
}

/// Console control handler: handle (swallow) Ctrl+C and Ctrl+Break; leave close, logoff and
/// shutdown to the default handler.
unsafe extern "system" fn keep_waiting(ctrl_type: u32) -> windows::core::BOOL {
    windows::core::BOOL::from(ctrl_type == CTRL_C_EVENT || ctrl_type == CTRL_BREAK_EVENT)
}

/// Block until a handle is signalled, up to `ms` milliseconds. True when it was signalled.
pub(super) fn wait(h: HANDLE, ms: u32) -> Result<bool> {
    // SAFETY: plain FFI call on a valid waitable handle.
    let event = unsafe { WaitForSingleObject(h, ms) };
    match event {
        WAIT_OBJECT_0 => Ok(true),
        WAIT_TIMEOUT => Ok(false),
        other => bail!("WaitForSingleObject failed: {:#x} ({})", other.0, windows::core::Error::from_thread()),
    }
}
