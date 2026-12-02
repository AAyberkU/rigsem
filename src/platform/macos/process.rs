//! libproc wrappers: process identity, memory, CPU time and the process list.
//!
//! A process is identified by its PID plus its start time (microseconds since the Unix epoch,
//! from `proc_bsdinfo`), so a reused PID is never mistaken for the old process.

use crate::types::ProcId;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// One running process, as much as the callers need.
#[derive(Debug, Clone)]
pub(super) struct ProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    /// Start time in microseconds since the Unix epoch.
    pub start_time: u64,
    /// Executable name (`pbi_name`, falling back to the 16-character `pbi_comm`).
    pub name: String,
    pub zombie: bool,
}

impl ProcessEntry {
    pub fn id(&self) -> ProcId {
        ProcId { pid: self.pid, start_time: self.start_time }
    }
}

/// Process info for `pid`, or None when it does not exist (or cannot be read).
pub(super) fn entry(pid: u32) -> Option<ProcessEntry> {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::zeroed();
    let size = size_of::<libc::proc_bsdinfo>() as libc::c_int;
    // SAFETY: the buffer is `size` bytes, the size of the struct PROC_PIDTBSDINFO fills.
    let got = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTBSDINFO, 0, info.as_mut_ptr().cast(), size) };
    if got != size {
        return None;
    }
    // SAFETY: the kernel filled the whole struct (got == size).
    let info = unsafe { info.assume_init() };
    let name = c_chars(&info.pbi_name);
    let name = if name.is_empty() { c_chars(&info.pbi_comm) } else { name };
    Some(ProcessEntry {
        pid: info.pbi_pid,
        ppid: info.pbi_ppid,
        start_time: info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec,
        name,
        zombie: info.pbi_status == libc::SZOMB,
    })
}

fn c_chars(chars: &[libc::c_char]) -> String {
    let bytes: Vec<u8> = chars.iter().take_while(|&&c| c != 0).map(|&c| c as u8).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

/// Every process the caller may inspect. Processes that vanish while listing are skipped.
pub(super) fn entries() -> Vec<ProcessEntry> {
    // SAFETY: a null buffer asks for the number of PIDs.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    // Room for processes that start between the two calls.
    let mut pids = vec![0 as libc::pid_t; count as usize + 64];
    let bytes = (pids.len() * size_of::<libc::pid_t>()) as libc::c_int;
    // SAFETY: `pids` is `bytes` bytes long.
    let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    if got <= 0 {
        return Vec::new();
    }
    pids.truncate(got as usize);
    pids.into_iter().filter(|&p| p > 0).filter_map(|p| entry(p as u32)).filter(|e| !e.zombie).collect()
}

/// Memory use and CPU time of one process.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Usage {
    /// Physical footprint in bytes (what Activity Monitor shows as "Memory").
    pub footprint: u64,
    /// CPU time (user + system) in nanoseconds.
    pub cpu_ns: u64,
}

/// Measure one process. None when it is gone or not readable.
pub(super) fn usage(pid: u32) -> Option<Usage> {
    let mut info = std::mem::MaybeUninit::<libc::rusage_info_v2>::zeroed();
    // SAFETY: the buffer is a rusage_info_v2, the layout RUSAGE_INFO_V2 fills.
    let rc = unsafe { libc::proc_pid_rusage(pid as libc::c_int, libc::RUSAGE_INFO_V2, info.as_mut_ptr().cast()) };
    if rc == 0 {
        // SAFETY: the call succeeded and filled the struct.
        let info = unsafe { info.assume_init() };
        return Some(Usage {
            footprint: info.ri_phys_footprint,
            cpu_ns: mach_to_ns(info.ri_user_time + info.ri_system_time),
        });
    }
    // Fall back to the task info (resident size, no footprint) when rusage is refused.
    let mut task = std::mem::MaybeUninit::<libc::proc_taskinfo>::zeroed();
    let size = size_of::<libc::proc_taskinfo>() as libc::c_int;
    // SAFETY: the buffer is `size` bytes, the size of the struct PROC_PIDTASKINFO fills.
    let got = unsafe { libc::proc_pidinfo(pid as libc::c_int, libc::PROC_PIDTASKINFO, 0, task.as_mut_ptr().cast(), size) };
    if got != size {
        return None;
    }
    // SAFETY: the kernel filled the whole struct.
    let task = unsafe { task.assume_init() };
    Some(Usage { footprint: task.pti_resident_size, cpu_ns: mach_to_ns(task.pti_total_user + task.pti_total_system) })
}

/// Mach absolute time ticks to nanoseconds. The ratio is 1:1 on Intel and 125:3 on Apple Silicon.
// The libc crate marks `mach_timebase_info` as deprecated in favour of `mach2`; one extra crate is
// not worth it for two calls.
#[allow(deprecated)]
pub(super) fn mach_to_ns(ticks: u64) -> u64 {
    static RATIO: OnceLock<(u64, u64)> = OnceLock::new();
    let &(numer, denom) = RATIO.get_or_init(|| {
        let mut info = libc::mach_timebase_info { numer: 0, denom: 0 };
        // SAFETY: `info` is a valid out-pointer.
        let rc = unsafe { libc::mach_timebase_info(&mut info) };
        if rc == 0 && info.numer > 0 && info.denom > 0 { (u64::from(info.numer), u64::from(info.denom)) } else { (1, 1) }
    });
    (u128::from(ticks) * u128::from(numer) / u128::from(denom)) as u64
}

pub fn current_process() -> ProcId {
    let pid = std::process::id();
    ProcId { pid, start_time: entry(pid).map_or(0, |e| e.start_time) }
}

/// Is the process alive? A start time of 0 means "unknown": then only the PID is checked.
pub fn is_alive(p: &ProcId) -> bool {
    match entry(p.pid) {
        Some(e) => !e.zombie && (p.start_time == 0 || e.start_time == p.start_time),
        // proc_pidinfo can be refused for other users' processes; kill(pid, 0) tells EPERM from ESRCH.
        None => {
            // SAFETY: signal 0 only checks that the process exists.
            let rc = unsafe { libc::kill(p.pid as libc::pid_t, 0) };
            p.start_time == 0 && (rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
        }
    }
}

/// This process's live parent chain (libproc), nearest first: see `platform::parent_chain`.
/// A start time that no longer matches (the process exited, its PID was reused) ends the chain.
pub fn ancestors() -> Vec<ProcId> {
    let parent = |c: &ProcId| {
        let me = entry(c.pid).filter(|e| e.start_time == c.start_time)?;
        entry(me.ppid).filter(|p| !p.zombie).map(|p| p.id())
    };
    super::super::parent_chain(current_process(), parent)
}

/// Find an executable like a shell would: a name with a slash is used as given (unless it is
/// missing or a directory), otherwise each PATH entry in order; only regular files with an
/// execute bit count.
pub fn resolve_program(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if name.contains('/') {
        return std::fs::metadata(p).is_ok_and(|m| !m.is_dir()).then(|| p.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .filter(|d| !d.as_os_str().is_empty())
        .map(|d| d.join(name))
        .find(|c| is_executable(c))
}

fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// Set once `ignore_ctrl_c` replaced a default SIGINT disposition, so `Job::spawn` can give the
/// child the default back (an ignored signal would otherwise survive `exec`).
static SIGINT_WAS_DEFAULT: AtomicBool = AtomicBool::new(false);

pub(super) fn child_should_reset_sigint() -> bool {
    SIGINT_WAS_DEFAULT.load(Ordering::Relaxed)
}

/// While waiting on a child, let Ctrl+C reach the child but not end rigsem.
pub fn ignore_ctrl_c() {
    // SAFETY: installing SIG_IGN is async-signal-safe and touches no Rust state.
    let old = unsafe { libc::signal(libc::SIGINT, libc::SIG_IGN) };
    if old != libc::SIG_IGN && old != libc::SIG_ERR {
        SIGINT_WAS_DEFAULT.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_process_is_alive_with_its_start_time() {
        let me = current_process();
        assert_eq!(me.pid, std::process::id());
        assert!(me.start_time > 1_600_000_000_000_000, "{me:?}");
        assert!(is_alive(&me));
        assert!(!is_alive(&ProcId { start_time: me.start_time + 1, ..me }), "a reused PID must not match");
    }

    #[test]
    fn unknown_pid_is_not_alive() {
        assert!(!is_alive(&ProcId { pid: 2_000_000_000, start_time: 5 }));
        assert!(!is_alive(&ProcId { pid: 2_000_000_000, start_time: 0 }));
    }

    #[test]
    fn usage_of_own_process_is_positive() {
        let u = usage(std::process::id()).unwrap();
        assert!(u.footprint > 0 && u.cpu_ns > 0, "{u:?}");
    }

    /// CPU time of this process from `getrusage`, ns.
    fn rusage_self_ns() -> u64 {
        // SAFETY: zeroed rusage is a valid out-value.
        let mut ru: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `ru` is a valid out-pointer.
        assert_eq!(unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut ru) }, 0);
        let micros = |t: libc::timeval| t.tv_sec.max(0) as u64 * 1_000_000 + t.tv_usec.max(0) as u64;
        (micros(ru.ru_utime) + micros(ru.ru_stime)) * 1000
    }

    /// Pins the Mach tick conversion: the CPU time `usage` reports (Mach ticks converted with
    /// `mach_timebase_info`) agrees with `getrusage`, which counts in microseconds. A wrong ratio
    /// (ticks taken as ns) is off by a factor of about 41 on Apple Silicon.
    #[test]
    fn cpu_time_agrees_with_getrusage() {
        let start = std::time::Instant::now();
        let mut x = 0u64;
        while start.elapsed() < std::time::Duration::from_millis(300) {
            x = std::hint::black_box(x.wrapping_add(1));
        }
        let before = rusage_self_ns();
        let mine = usage(std::process::id()).unwrap().cpu_ns;
        let after = rusage_self_ns();
        // Other test threads may run in between; the bounds only widen with them.
        let slack = 50_000_000;
        assert!(before >= 250_000_000, "{before} ns");
        assert!(mine + slack >= before / 10 * 9 && mine <= after / 10 * 11 + slack, "{before} <= {mine} <= {after} ns");
    }

    #[test]
    fn process_list_contains_us_and_launchd() {
        let all = entries();
        let me = all.iter().find(|e| e.pid == std::process::id()).unwrap();
        assert_eq!(me.ppid, std::os::unix::process::parent_id());
        // Processes of other users (and launchd) may be unreadable; the caller's own parent is not.
        assert!(all.iter().any(|e| e.pid == me.ppid));
    }

    #[test]
    fn resolve_finds_executables_only() {
        assert!(resolve_program("sh").is_some_and(|p| p.is_absolute() && p.ends_with("sh")));
        assert_eq!(resolve_program("/bin/sh"), Some(PathBuf::from("/bin/sh")));
        assert_eq!(resolve_program("rigsem-no-such-program-x"), None);
        assert_eq!(resolve_program("/nonexistent/rigsem"), None);
        // A directory is not a program, with or without a slash.
        assert_eq!(resolve_program("/bin"), None);
        assert_eq!(resolve_program("bin"), None);
        // A plain file on PATH without an execute bit is not a program.
        let dir = std::env::temp_dir().join(format!("rigsem-resolve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("data.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(!is_executable(&file));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }
}
