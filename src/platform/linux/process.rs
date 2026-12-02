//! /proc readers: process identity, CPU time, memory and the process list.
//!
//! A process is identified by its PID plus its start time (clock ticks since boot, field 22 of
//! `/proc/<pid>/stat`), so a reused PID is never mistaken for the old process.

use super::read;
use crate::types::ProcId;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

/// One process as `/proc/<pid>/stat` describes it.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct ProcessEntry {
    pub pid: u32,
    pub ppid: u32,
    /// Start time in clock ticks since boot.
    pub start_time: u64,
    /// `comm`: the executable name, cut to 15 bytes by the kernel.
    pub name: String,
    /// Exited but not yet reaped (state Z or X).
    pub zombie: bool,
    /// Own CPU time (user + system), ns.
    pub cpu_ns: u64,
    /// CPU time of the children this process has reaped (cutime + cstime), ns.
    pub children_cpu_ns: u64,
}

impl ProcessEntry {
    pub fn id(&self) -> ProcId {
        ProcId { pid: self.pid, start_time: self.start_time }
    }
}

/// Clock ticks per second (`sysconf(_SC_CLK_TCK)`, 100 on almost every system).
fn ticks_per_second() -> u64 {
    static TICKS: OnceLock<u64> = OnceLock::new();
    // SAFETY: sysconf has no pointer arguments.
    *TICKS.get_or_init(|| u64::try_from(unsafe { libc::sysconf(libc::_SC_CLK_TCK) }).ok().filter(|&t| t > 0).unwrap_or(100))
}

pub(super) fn page_size() -> u64 {
    static PAGE: OnceLock<u64> = OnceLock::new();
    // SAFETY: sysconf has no pointer arguments.
    *PAGE.get_or_init(|| u64::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) }).ok().filter(|&p| p > 0).unwrap_or(4096))
}

fn ticks_to_ns(ticks: u64) -> u64 {
    (u128::from(ticks) * 1_000_000_000 / u128::from(ticks_per_second())) as u64
}

/// Parse one `/proc/<pid>/stat` line. The name is in parentheses and may itself contain spaces
/// and parentheses, so the fields are counted from the last `)`.
pub(super) fn parse_stat(text: &str) -> Option<ProcessEntry> {
    let open = text.find('(')?;
    let close = text.rfind(')')?;
    let pid = text[..open].trim().parse().ok()?;
    let name = text.get(open + 1..close)?.to_string();
    // Fields after the name, starting with field 3 (state).
    let f: Vec<&str> = text.get(close + 1..)?.split_whitespace().collect();
    let num = |i: usize| f.get(i).and_then(|s| s.parse::<u64>().ok());
    let state = f.first()?.chars().next()?;
    Some(ProcessEntry {
        pid,
        ppid: u32::try_from(num(1)?).ok()?,
        start_time: num(19)?,
        name,
        zombie: matches!(state, 'Z' | 'X' | 'x'),
        cpu_ns: ticks_to_ns(num(11)? + num(12)?),
        children_cpu_ns: ticks_to_ns(num(13)? + num(14)?),
    })
}

/// The process with this PID, or None when it does not exist (or is hidden from us).
pub(super) fn entry(pid: u32) -> Option<ProcessEntry> {
    parse_stat_bytes(&std::fs::read(format!("/proc/{pid}/stat")).ok()?)
}

/// `/proc/<pid>/stat` as raw bytes. The kernel cuts `comm` to 15 bytes, possibly inside a
/// multi-byte UTF-8 character, so the text is decoded lossily instead of being rejected.
pub(super) fn parse_stat_bytes(bytes: &[u8]) -> Option<ProcessEntry> {
    parse_stat(&String::from_utf8_lossy(bytes))
}

/// Every process in /proc, zombies included. Processes that vanish while listing are skipped.
pub(super) fn entries() -> Vec<ProcessEntry> {
    let Ok(dir) = std::fs::read_dir("/proc") else { return Vec::new() };
    dir.filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok()).filter_map(entry).collect()
}

/// Memory of one process in bytes: its proportional set size (PSS, `/proc/<pid>/smaps_rollup`),
/// so pages shared inside a process tree (libraries, forked memory) are counted once. Falls back
/// to the resident set size (`statm`) when smaps is not readable (for example a setuid program).
pub(super) fn memory_bytes(pid: u32) -> Option<u64> {
    if let Some(text) = read(format!("/proc/{pid}/smaps_rollup"))
        && let Some(kib) = kib_field(&text, "Pss:")
    {
        return Some(kib * 1024);
    }
    let statm = read(format!("/proc/{pid}/statm"))?;
    let pages: u64 = statm.split_whitespace().nth(1)?.parse().ok()?;
    Some(pages * page_size())
}

/// The number of a `Key:   1234 kB` line.
pub(super) fn kib_field(text: &str, key: &str) -> Option<u64> {
    text.lines().find_map(|l| l.strip_prefix(key)).and_then(|rest| rest.split_whitespace().next()?.parse().ok())
}

pub fn current_process() -> ProcId {
    let pid = std::process::id();
    ProcId { pid, start_time: entry(pid).map_or(0, |e| e.start_time) }
}

/// Is the process alive? A start time of 0 means "unknown": then only the PID is checked.
pub fn is_alive(p: &ProcId) -> bool {
    match entry(p.pid) {
        Some(e) => !e.zombie && (p.start_time == 0 || e.start_time == p.start_time),
        // /proc may hide other users' processes (hidepid); kill(pid, 0) tells EPERM from ESRCH.
        None => {
            // SAFETY: signal 0 only checks that the process exists.
            let rc = unsafe { libc::kill(p.pid as libc::pid_t, 0) };
            p.start_time == 0 && (rc == 0 || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM))
        }
    }
}

/// This process's live parent chain (/proc), nearest first: see `platform::parent_chain`.
/// A start time that no longer matches (the process exited, its PID was reused) ends the chain.
pub fn ancestors() -> Vec<ProcId> {
    let parent = |c: &ProcId| {
        let me = entry(c.pid).filter(|e| e.start_time == c.start_time)?;
        entry(me.ppid).filter(|p| !p.zombie).map(|p| p.id())
    };
    super::super::parent_chain(current_process(), parent)
}

/// Find an executable like a shell would: a name with a slash is used as given unless it is
/// missing or a directory, otherwise each PATH entry in order; only regular files with an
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
    fn stat_parsing_handles_odd_names() {
        let line = "4242 (a) b (c)) S 1 4242 4242 0 -1 4194560 100 0 0 0 250 50 30 20 20 0 1 0 98765 1000 10 1844";
        let e = parse_stat(line).unwrap();
        assert_eq!((e.pid, e.ppid, e.start_time), (4242, 1, 98765));
        assert_eq!(e.name, "a) b (c)");
        assert!(!e.zombie);
        let tick = ticks_to_ns(1);
        assert_eq!((e.cpu_ns, e.children_cpu_ns), (300 * tick, 50 * tick));
        let zombie = line.replace(") S ", ") Z ");
        assert!(parse_stat(&zombie).unwrap().zombie);
        assert_eq!(parse_stat("garbage"), None);
        assert_eq!(parse_stat("12 (x) S 1"), None);
    }

    #[test]
    fn stat_with_a_name_cut_inside_a_character_is_parsed() {
        // "abcdefghijklmnö" is 16 bytes; the kernel keeps 15, the first byte of "ö" (0xC3).
        let mut line = b"4242 (abcdefghijklmn".to_vec();
        line.push(0xC3);
        line.extend_from_slice(b") S 1 4242 4242 0 -1 4194560 100 0 0 0 250 50 30 20 20 0 1 0 98765 1000 10 1844\n");
        assert!(std::str::from_utf8(&line).is_err());
        let e = parse_stat_bytes(&line).unwrap();
        assert_eq!((e.pid, e.ppid, e.start_time), (4242, 1, 98765));
        assert_eq!(e.name, "abcdefghijklmn\u{FFFD}");
    }

    #[test]
    fn own_process_is_alive_with_its_start_time() {
        let me = current_process();
        assert_eq!(me.pid, std::process::id());
        assert!(me.start_time > 0, "{me:?}");
        assert!(is_alive(&me));
        assert!(!is_alive(&ProcId { start_time: me.start_time + 1, ..me }), "a reused PID must not match");
    }

    #[test]
    fn unknown_pid_is_not_alive() {
        assert!(!is_alive(&ProcId { pid: 2_000_000_000, start_time: 5 }));
        assert!(!is_alive(&ProcId { pid: 2_000_000_000, start_time: 0 }));
    }

    #[test]
    fn own_memory_and_cpu_are_positive() {
        assert!(memory_bytes(std::process::id()).unwrap() > 0);
        // Burn a little CPU so the tick counter moves.
        let t = std::time::Instant::now();
        let mut x = 0u64;
        while t.elapsed() < std::time::Duration::from_millis(30) {
            x = x.wrapping_add(std::hint::black_box(1));
        }
        assert!(x > 0);
        assert!(entry(std::process::id()).unwrap().cpu_ns > 0);
    }

    #[test]
    fn process_list_contains_us_and_our_parent() {
        let all = entries();
        let me = all.iter().find(|e| e.pid == std::process::id()).unwrap();
        assert_eq!(me.ppid, std::os::unix::process::parent_id());
        assert!(all.iter().any(|e| e.pid == me.ppid));
    }

    #[test]
    fn kib_fields() {
        let text = "Rss:   2784 kB\nPss:    196 kB\nPss_Anon:   112 kB\n";
        assert_eq!(kib_field(text, "Pss:"), Some(196));
        assert_eq!(kib_field(text, "Swap:"), None);
    }

    #[test]
    fn resolve_finds_executables_only() {
        assert!(resolve_program("sh").is_some_and(|p| p.is_absolute() && p.ends_with("sh")));
        assert_eq!(resolve_program("/bin/sh"), Some(PathBuf::from("/bin/sh")));
        assert_eq!(resolve_program("rigsem-no-such-program-x"), None);
        assert_eq!(resolve_program("/nonexistent/rigsem"), None);
        let dir = std::env::temp_dir().join(format!("rigsem-resolve-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        // A directory is not a program, as on macOS.
        assert_eq!(resolve_program(dir.to_str().unwrap()), None);
        assert_eq!(resolve_program("/tmp/"), None);
        let file = dir.join("data.txt");
        std::fs::write(&file, "x").unwrap();
        assert!(!is_executable(&file));
        let _ = std::fs::remove_file(&file);
        let _ = std::fs::remove_dir(&dir);
    }
}
