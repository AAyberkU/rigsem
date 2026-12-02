//! Operating-system layer. The rest of rigsem talks to the machine only through this module.
//!
//! Windows is implemented in `windows/`, macOS in `macos/`, Linux in `linux/`. Other systems get
//! `unsupported.rs`, which compiles everywhere, returns a clear "not supported yet" error for
//! measuring the machine and still runs jobs as plain child processes (fail open), so a new port
//! only has to add one sibling module with the same public items.

use crate::types::{GpuInfo, JobSample, LimitKind, ProcId, SystemSnapshot};
use std::ffi::OsString;
use std::path::PathBuf;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use self::windows::*;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
pub use self::macos::*;

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use self::linux::*;

/// How much memory the GPU may use, MiB, where the system caps it below the machine (Apple
/// Silicon: the Metal working-set limit). None = unknown or no such cap.
#[cfg(not(target_os = "macos"))]
pub fn gpu_working_set_limit_mb() -> Option<u64> {
    None
}

// SIGTERM, grace period, SIGKILL at a job's maximum run time (Linux and macOS; tested everywhere).
#[cfg(any(target_os = "linux", target_os = "macos", test))]
mod stop;

#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
mod unsupported;
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
pub use self::unsupported::*;

/// Stand-in where there is no power assertion (`macos.keep_awake` is macOS only).
#[cfg(not(target_os = "macos"))]
#[derive(Debug)]
pub struct KeepAwake;

#[cfg(not(target_os = "macos"))]
impl KeepAwake {
    pub fn acquire(_reason: &str) -> anyhow::Result<KeepAwake> {
        anyhow::bail!("keeping the machine awake is only supported on macOS")
    }

    /// Nothing to release here; never reached, `acquire` always fails.
    pub fn release(self) {}
}

/// The exit code of `rigsem run` (and of the job's processes) when rigsem ended the job at an
/// opt-in runaway limit (`windows.memory_limit_*`, `windows.active_process_limit`).
pub const LIMIT_EXIT_CODE: i32 = 125;

/// How a job is started. Every field is soft except the opt-in Windows runaway limits
/// (`memory_limit_mb`, `active_process_limit`); the maximum run time is enforced by the runner
/// through `Job::kill_tree`, not here.
#[derive(Debug, Clone, PartialEq)]
pub struct LaunchOptions {
    /// Below Normal CPU priority for the whole process tree (job-object priority limit; nice +10 on macOS and Linux).
    pub below_normal: bool,
    /// Low memory (page) priority, so Windows trims the job's pages before the user's apps. Ignored on macOS
    /// and Linux (no per-process equivalent that is not about killing).
    pub low_memory_priority: bool,
    /// Very low I/O priority.
    pub low_io_priority: bool,
    /// Keep this many highest-numbered logical threads out of the job's affinity (0 = none). Ignored on macOS.
    /// On Linux the child's `sched_setaffinity` mask, which the job's own programs may widen again.
    pub reserve_threads: u32,
    /// Linux only: start the job in its own transient systemd user scope with these weights
    /// (`linux.systemd_scope`). Weights only, never a quota or limit; where no user manager is
    /// reachable the job starts as without it. Ignored elsewhere.
    pub systemd_scope: Option<ScopeWeights>,
    /// Windows only: the job object allows breakaway (`JOB_OBJECT_LIMIT_BREAKAWAY_OK`), so a
    /// program that asks for `CREATE_BREAKAWAY_FROM_JOB` can start its children outside the job
    /// (`windows.allow_breakaway`, `rigsem run --allow-breakaway`). Off by default: Git Bash then
    /// starts every program outside the job and the job measures almost nothing. Ignored elsewhere.
    pub allow_breakaway: bool,
    /// macOS only: also put the job in the system background band (`macos.qos = "background"`,
    /// `rigsem run --qos background`). Ignored elsewhere.
    pub background_qos: bool,
    /// Windows only: start the job's root process with `STARTF_USESHOWWINDOW` and
    /// `SW_SHOWMINNOACTIVE`, so its first window opens minimised and does not take focus
    /// (`windows.background_windows`, on by default; `rigsem run --focus` turns it off for one
    /// job). Ignored elsewhere.
    pub background_windows: bool,
    /// Windows only, opt-in (`windows.memory_limit_*`): the most memory, in MiB, that all processes of
    /// the job may commit together. Past it, allocations fail and rigsem stops the job
    /// (`Job::limit_hit`). None = no limit. Ignored elsewhere.
    pub memory_limit_mb: Option<u64>,
    /// Windows only, opt-in (`windows.active_process_limit`): the most processes that may be alive in the
    /// job at once. None = no limit. Ignored elsewhere.
    pub active_process_limit: Option<u32>,
    /// Variables set in the job's environment on top of the inherited one (`RIGSEM_JOB`).
    /// Passed to the child instead of changing rigsem's own environment.
    pub env: Vec<(OsString, OsString)>,
}

impl Default for LaunchOptions {
    fn default() -> Self {
        Self {
            below_normal: true,
            low_memory_priority: true,
            low_io_priority: true,
            reserve_threads: 0,
            systemd_scope: None,
            allow_breakaway: false,
            background_qos: false,
            background_windows: true,
            memory_limit_mb: None,
            active_process_limit: None,
            env: Vec::new(),
        }
    }
}

/// Only Windows has runaway limits (see `LaunchOptions`), so no other job ever hits one.
#[cfg(not(windows))]
impl Job {
    /// Which opt-in runaway limit stopped the job, if any.
    pub fn limit_hit(&mut self) -> Option<LimitKind> {
        None
    }
}

/// Weights of a job's systemd scope (`CPUWeight`, `IOWeight`; systemd's default is 100).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeWeights {
    /// 1 to 10000.
    pub cpu: u32,
    /// 1 to 10000, or 0 to leave `IOWeight` unset.
    pub io: u32,
}

/// One line of `rigsem doctor`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub struct Check {
    pub name: String,
    pub ok: bool,
    pub detail: String,
}

/// The `doctor` line for a `[vram] adapter` text that matches no GPU name (the default GPU is
/// used then), as the platform selection does: trimmed, case-insensitive, substring.
#[cfg(any(target_os = "linux", windows))]
pub(crate) fn adapter_warning<'a>(
    wanted: Option<&str>,
    mut names: impl Iterator<Item = &'a str>,
    default_name: Option<&str>,
) -> Option<Check> {
    let wanted = wanted.map(str::trim).filter(|w| !w.is_empty())?;
    let lower = wanted.to_lowercase();
    if names.any(|n| n.to_lowercase().contains(&lower)) {
        return None;
    }
    let using = default_name.map_or("no GPU".to_string(), |n| format!("the default ({n})"));
    Some(Check {
        name: "vram adapter".into(),
        ok: true,
        detail: format!("warning: [vram] adapter = \"{wanted}\" matches no GPU; using {using}"),
    })
}

/// The longest parent chain `ancestors` follows (see docs/DESIGN.md "Nested runs").
pub(crate) const MAX_ANCESTORS: usize = 64;

/// The parent chain above `start`, nearest first, without `start` itself. `parent_of` gives
/// the parent of a process (None when unknown, exited or the chain ends). Stops at PID 0, at a
/// loop and after `MAX_ANCESTORS` entries.
#[cfg_attr(not(any(windows, target_os = "macos", target_os = "linux")), allow(dead_code))]
pub(crate) fn parent_chain(start: ProcId, parent_of: impl Fn(&ProcId) -> Option<ProcId>) -> Vec<ProcId> {
    let mut chain: Vec<ProcId> = Vec::new();
    let mut cur = start;
    while chain.len() < MAX_ANCESTORS {
        match parent_of(&cur) {
            Some(p) if p.pid != 0 && p.pid != start.pid && !chain.iter().any(|c| c.pid == p.pid) => {
                chain.push(p);
                cur = p;
            }
            _ => break,
        }
    }
    chain
}

// Each platform module must provide exactly these items (checked by the compiler through use):
//
// pub struct Probe;                         // holds open counters between calls; cheap to reuse
// impl Probe {
//     pub fn new(cfg: &crate::config::Config) -> anyhow::Result<Probe>;
//     pub fn snapshot(&mut self) -> anyhow::Result<SystemSnapshot>;
//     /// Name of a running game, or None. `exclude` = PIDs of rigsem jobs (never a game).
//     pub fn detect_game(&mut self, exclude: &[u32]) -> anyhow::Result<Option<String>>;
// }
// pub struct Job;
// impl Job {
//     /// Start `program args` with inherited stdio, cwd and environment, inside a new job
//     /// object, applying `opts` to the whole tree. Never sets kill-on-close.
//     pub fn spawn(program: &std::path::Path, args: &[OsString], opts: &LaunchOptions) -> anyhow::Result<Job>;
//     pub fn root(&self) -> ProcId;
//     /// Wait up to `timeout` for the root process to exit; Some(exit code) when it has.
//     pub fn wait_timeout(&mut self, timeout: std::time::Duration) -> anyhow::Result<Option<i32>>;
//     /// Stop the whole tree: the root and every descendant, however deep. Used only when a job
//     /// reaches its maximum run time (`--max-time`). Linux and macOS: SIGTERM, up to 5 s for the
//     /// tree to exit, then SIGKILL (see `stop`); Windows: `TerminateJobObject` at once. Returns
//     /// once nothing is left; the root is reaped by a later `wait_timeout`.
//     pub fn kill_tree(&mut self) -> anyhow::Result<()>;
//     /// Measure the tree. `with_gpu` = also read GPU counters (more expensive).
//     /// Also applies memory/IO priority to members that joined since the last call.
//     pub fn sample(&mut self, with_gpu: bool) -> anyhow::Result<JobSample>;
//     /// Which opt-in runaway limit stopped the job, if any (Windows only; the others use the
//     /// `impl Job` above that always answers None).
//     pub fn limit_hit(&mut self) -> Option<LimitKind>;
// }
// pub fn current_process() -> ProcId;
// pub fn is_alive(p: &ProcId) -> bool;
// /// This process's live parent chain with start times, nearest first, at most
// /// `MAX_ANCESTORS` entries; it ends where a parent is unknown or has exited.
// pub fn ancestors() -> Vec<ProcId>;
// /// A plain child for a nested run: inherited stdio, environment and priority; Ctrl+C reaches
// /// it as if rigsem were not there (see `ignore_ctrl_c`).
// pub fn plain_command(program: &std::path::Path, args: &[OsString]) -> std::process::Command;
// /// Find an executable like a shell would: absolute/relative paths as given, otherwise each
// /// PATH entry in order, trying PATHEXT extensions when the name has none.
// pub fn resolve_program(name: &str) -> Option<PathBuf>;
// /// While waiting on a child, let Ctrl+C reach the child but not end rigsem.
// pub fn ignore_ctrl_c();
// pub fn list_gpus() -> anyhow::Result<Vec<GpuInfo>>;
// /// Platform checks; the config decides which GPU is the default (`[vram] adapter`).
// pub fn doctor(cfg: &crate::config::Config) -> Vec<Check>;
// /// macOS: holds a power assertion that stops idle system sleep until dropped (on by default).
// pub struct KeepAwake;  impl KeepAwake { pub fn acquire(reason: &str) -> anyhow::Result<KeepAwake>; pub fn release(self); }

#[allow(dead_code)]
fn _signature_check() {
    // Compile-time check that the platform module exposes the expected API.
    fn _f(cfg: &crate::config::Config) -> anyhow::Result<()> {
        let mut probe = Probe::new(cfg)?;
        let _: SystemSnapshot = probe.snapshot()?;
        let _: Option<String> = probe.detect_game(&[])?;
        let args: Vec<OsString> = Vec::new();
        let mut job = Job::spawn(std::path::Path::new("x"), &args, &LaunchOptions::default())?;
        let _: ProcId = job.root();
        let _: Option<i32> = job.wait_timeout(std::time::Duration::from_millis(1))?;
        job.kill_tree()?;
        let _: JobSample = job.sample(true)?;
        let _: Option<LimitKind> = job.limit_hit();
        let _: ProcId = current_process();
        let _: bool = is_alive(&current_process());
        let _: Vec<ProcId> = ancestors();
        let _: std::process::Command = plain_command(std::path::Path::new("x"), &args);
        let _: Option<PathBuf> = resolve_program("x");
        ignore_ctrl_c();
        let _: Vec<GpuInfo> = list_gpus()?;
        let _: Vec<Check> = doctor(cfg);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_ANCESTORS, parent_chain};
    use crate::types::ProcId;

    fn id(pid: u32) -> ProcId {
        ProcId { pid, start_time: u64::from(pid) * 10 }
    }

    #[test]
    fn parent_chain_lists_ancestors_nearest_first() {
        let parent = |p: &ProcId| match p.pid {
            30 => Some(id(20)),
            20 => Some(id(10)),
            10 => Some(id(1)),
            1 => Some(id(0)),
            _ => None,
        };
        assert_eq!(parent_chain(id(30), parent), vec![id(20), id(10), id(1)]);
        assert_eq!(parent_chain(id(77), parent), vec![]);
        // A loop ends the walk.
        assert_eq!(parent_chain(id(5), |_| Some(id(5))), vec![]);
        assert_eq!(parent_chain(id(5), |p| Some(id(if p.pid == 5 { 6 } else { 5 }))), vec![id(6)]);
    }

    #[test]
    fn parent_chain_stops_after_max_ancestors() {
        let chain = parent_chain(id(1000), |p| Some(id(p.pid + 1)));
        assert_eq!(chain.len(), MAX_ANCESTORS);
        assert_eq!(chain[0], id(1001));
    }
}
