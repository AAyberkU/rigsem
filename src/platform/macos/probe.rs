//! Machine snapshot (RAM, CPUs, the Apple GPU) and game detection.

use super::doctor::apple_gpu;
use super::gpu;
use super::process::{ProcessEntry, entries, is_alive};
use super::{logical_cpus, mib, sysctl_u64};
use crate::config::Config;
use crate::types::{GpuInfo, GpuSnapshot, ProcId, SystemSnapshot};
use anyhow::{Result, bail};
use std::collections::{HashMap, VecDeque};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Holds the config values the snapshot needs; cheap to reuse.
pub struct Probe {
    ram_total_override_mb: Option<u64>,
    vram_total_override_mb: Option<u64>,
    gpu: Option<GpuInfo>,
    games: Vec<String>,
    /// The `[power]` rules; the power state is read only for the ones that are on.
    power: crate::config::PowerConfig,
    /// Swap in use at the last `SWAP_SNAPSHOTS` snapshots, bytes, oldest first.
    swap_seen: VecDeque<u64>,
    threshold_percent: f32,
    /// GPU time per PID (ns) at the start of the current game-check window, and when it was read.
    gpu_seen: Option<(Instant, HashMap<u32, u64>)>,
    /// The process found busy on the GPU when the last window closed (PID, name).
    gpu_game: Option<(u32, String)>,
}

/// Processes that hold the GPU for the desktop itself, never a game.
const NEVER_GAMES: &[&str] = &["WindowServer"];

/// Shortest window over which a process's GPU % is judged. The driver adds GPU time to the
/// counters in chunks every few seconds, so a shorter window can read 0 % for a busy game.
const GPU_WINDOW: Duration = Duration::from_secs(5);

/// Swap growth is measured against the lowest swap use of this many recent snapshots, so a jump
/// stays visible for several queue polls instead of one.
const SWAP_SNAPSHOTS: usize = 5;

impl Probe {
    pub fn new(cfg: &Config) -> Result<Probe> {
        Ok(Probe {
            ram_total_override_mb: cfg.ram.total_override_mb,
            vram_total_override_mb: cfg.vram.total_override_mb,
            gpu: apple_gpu(),
            swap_seen: VecDeque::new(),
            threshold_percent: cfg.gpu.game_gpu_threshold_percent,
            gpu_seen: None,
            gpu_game: None,
            power: cfg.power.clone(),
            games: cfg.gpu.game_processes.iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect(),
        })
    }

    pub fn snapshot(&mut self) -> Result<SystemSnapshot> {
        let (counts, swap) = read_vm(self.swap_seen.iter().min().copied())?;
        if let Some(swap) = swap {
            if self.swap_seen.len() >= SWAP_SNAPSHOTS {
                self.swap_seen.pop_front();
            }
            self.swap_seen.push_back(swap);
        }
        let (total, available) = (mib(counts.total_bytes), mib(available_bytes(&counts)));
        let (ram_total_mb, ram_available_mb) = match self.ram_total_override_mb {
            Some(cap) => (cap, available.min(cap)),
            None => (total, available),
        };
        let gpu = self.gpu.clone().map(|mut info| {
            if let Some(total) = self.vram_total_override_mb {
                info.dedicated_total_mb = total;
            }
            // Unified memory: this is RAM the GPU holds. It is shown as "used VRAM" only; admission
            // ignores it for integrated GPUs, so it is not counted twice against RAM.
            GpuSnapshot { info, dedicated_used_mb: gpu::read().map_or(0, |g| g.memory_mb) }
        });
        let p = &self.power;
        let power = super::power::read(
            p.defer_on_thermal.threshold_level().is_some(),
            p.min_battery_percent > 0,
            p.defer_in_low_power_mode,
        );
        Ok(SystemSnapshot { ram_total_mb, ram_available_mb, logical_cpus: logical_cpus(), gpu, power })
    }

    /// Name of a running game, or None. `exclude` = PIDs of rigsem jobs (never a game). A process
    /// named in `gpu.game_processes` is a game; so is any other process (not rigsem's own, not
    /// the window server) whose GPU time over a window of at least `GPU_WINDOW` is at least
    /// `gpu.game_gpu_threshold_percent` of the wall time (0 turns this off). The first check only
    /// takes the baseline, so nothing is found by GPU time before the first window closes; the
    /// verdict of a closed window holds until the next one closes, while that process lives. One
    /// IOKit walk per closed window; without GPU clients only names count.
    pub fn detect_game(&mut self, exclude: &[u32]) -> Result<Option<String>> {
        let procs = if self.games.is_empty() && self.threshold_percent <= 0.0 { Vec::new() } else { entries() };
        if let Some(p) =
            procs.iter().find(|p| !exclude.contains(&p.pid) && self.games.iter().any(|w| name_matches(&p.name, w)))
        {
            return Ok(Some(p.name.clone()));
        }
        if self.threshold_percent <= 0.0 {
            return Ok(None);
        }
        let (at, threshold) = (Instant::now(), self.threshold_percent);
        let window_closed = self.gpu_seen.as_ref().is_none_or(|(was, _)| at.duration_since(*was) >= GPU_WINDOW);
        // A failed or invalidated walk keeps the old baseline and verdict; the next call tries again.
        let walk = if window_closed { gpu::gpu_time_by_pid() } else { None };
        if let Some(now) = walk {
            let prev = self.gpu_seen.take();
            self.gpu_game = prev.as_ref().and_then(|(was, prev)| {
                let wall_ns = at.duration_since(*was).as_nanos() as u64;
                busiest(&now, prev, wall_ns, threshold, exclude, &procs)
            });
            self.gpu_seen = Some((at, merge_baseline(now, prev.map(|(_, p)| p), &procs)));
        }
        Ok(self
            .gpu_game
            .as_ref()
            .filter(|(pid, _)| !exclude.contains(pid) && is_alive(&ProcId { pid: *pid, start_time: 0 }))
            .map(|(_, name)| name.clone()))
    }
}

/// The busiest process over the window (`now` against `prev`, `wall_ns` long) at or above
/// `threshold` %, other than rigsem itself, `exclude` and the window server. A PID missing from
/// `prev` is ignored: it may have been missed by the earlier walk, and counting its whole GPU time
/// as this window's would make any long-running GPU user look busy.
fn busiest(
    now: &HashMap<u32, u64>,
    prev: &HashMap<u32, u64>,
    wall_ns: u64,
    threshold: f32,
    exclude: &[u32],
    procs: &[ProcessEntry],
) -> Option<(u32, String)> {
    let own = std::process::id();
    let mut busy: Vec<(u32, f32)> = gpu::percent_by_pid(now, prev, wall_ns)
        .into_iter()
        .filter(|&(pid, pct)| pct >= threshold && prev.contains_key(&pid) && pid != own && !exclude.contains(&pid))
        .collect();
    busy.sort_by(|a, b| b.1.total_cmp(&a.1));
    busy.into_iter()
        .map(|(pid, _)| (pid, procs.iter().find(|p| p.pid == pid).map_or_else(|| format!("pid {pid}"), |p| p.name.clone())))
        .find(|(_, name)| !NEVER_GAMES.iter().any(|n| name.eq_ignore_ascii_case(n)))
}

/// The next baseline: this walk, plus the earlier value of every PID this walk missed that is
/// still running, so a client the walk skipped is not counted from 0 when it shows up again.
fn merge_baseline(mut now: HashMap<u32, u64>, prev: Option<HashMap<u32, u64>>, procs: &[ProcessEntry]) -> HashMap<u32, u64> {
    for (pid, ns) in prev.unwrap_or_default() {
        if procs.iter().any(|p| p.pid == pid) {
            now.entry(pid).or_insert(ns);
        }
    }
    now
}

/// The memory counters the availability rule needs, in pages unless noted.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct VmCounts {
    pub free: u64,
    pub inactive: u64,
    pub purgeable: u64,
    /// File-backed pages (`external_page_count`): the part of memory that can be dropped, not swapped.
    pub file_backed: u64,
    pub page_size: u64,
    pub total_bytes: u64,
    /// `kern.memorystatus_level`: percent of memory the kernel considers available, if readable.
    pub level_percent: Option<u64>,
    /// Swap used now minus the lowest swap use of the recent snapshots, bytes (0 when it fell or is unknown).
    pub swap_growth_bytes: u64,
}

/// Memory a new job can take without pushing macOS into compression or swap, in bytes.
///
/// `free + purgeable + min(inactive, file_backed)`, minus swap that grew over the recent
/// snapshots, capped by `kern.memorystatus_level` x total. Why: plain free + inactive counts idle
/// app memory, and the kernel can only get that back by compressing or swapping it. Only free,
/// purgeable and file-backed inactive pages (cache) come back at no cost to running programs. The
/// level cap follows the kernel's own view when pressure rises, and growing swap means the pages
/// it took are gone for good. There is no reserve here: admission keeps `ram.margin_percent` free,
/// as on Windows.
pub(super) fn available_bytes(v: &VmCounts) -> u64 {
    let cheap_pages = v.free + v.purgeable + v.inactive.min(v.file_backed);
    let mut available = (cheap_pages * v.page_size).saturating_sub(v.swap_growth_bytes);
    if let Some(level) = v.level_percent {
        available = available.min(v.total_bytes / 100 * level.min(100));
    }
    available.min(v.total_bytes)
}

/// Swap in use, bytes (`vm.swapusage`, `xsw_usage`).
fn swap_used_bytes() -> Option<u64> {
    #[repr(C)]
    struct XswUsage {
        total: u64,
        avail: u64,
        used: u64,
        page_size: u32,
        /// `boolean_t`, a 32-bit integer.
        encrypted: u32,
    }
    let name = std::ffi::CString::new("vm.swapusage").ok()?;
    let mut usage = XswUsage { total: 0, avail: 0, used: 0, page_size: 0, encrypted: 0 };
    let mut len = size_of::<XswUsage>();
    // SAFETY: `usage` is a valid buffer of `len` bytes; the name is NUL-terminated.
    let rc = unsafe {
        libc::sysctlbyname(name.as_ptr(), (&mut usage as *mut XswUsage).cast(), &mut len, std::ptr::null_mut(), 0)
    };
    (rc == 0 && len == size_of::<XswUsage>()).then_some(usage.used)
}

/// The host port, taken once: every `mach_host_self` call adds a send right that is never freed.
// The libc crate marks the mach calls as deprecated in favour of `mach2`; one extra crate is not
// worth it for two calls.
#[allow(deprecated)]
fn host_port() -> libc::mach_port_t {
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    // SAFETY: plain Mach call without arguments.
    *HOST.get_or_init(|| unsafe { libc::mach_host_self() })
}

/// Read the counters. `previous_swap` is the swap use to measure growth from (the lowest of the
/// recent reads).
/// Returns the counters and the swap use now.
pub(super) fn read_vm(previous_swap: Option<u64>) -> Result<(VmCounts, Option<u64>)> {
    let Some(total_bytes) = sysctl_u64("hw.memsize") else { bail!("sysctl hw.memsize failed") };
    let page_size = sysctl_u64("vm.pagesize").filter(|&p| p > 0).unwrap_or(16_384);
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `stats` is a vm_statistics64 and `count` holds its size in 32-bit words.
    let rc = unsafe { libc::host_statistics64(host_port(), libc::HOST_VM_INFO64, stats.as_mut_ptr().cast(), &mut count) };
    if rc != 0 {
        bail!("host_statistics64 failed ({rc})");
    }
    // SAFETY: the call succeeded and filled the struct.
    let s = unsafe { stats.assume_init() };
    let swap = swap_used_bytes();
    let growth = match (previous_swap, swap) {
        (Some(before), Some(now)) => now.saturating_sub(before),
        _ => 0,
    };
    let counts = VmCounts {
        free: u64::from(s.free_count),
        inactive: u64::from(s.inactive_count),
        purgeable: u64::from(s.purgeable_count),
        file_backed: u64::from(s.external_page_count),
        page_size,
        total_bytes,
        level_percent: sysctl_u64("kern.memorystatus_level"),
        swap_growth_bytes: growth,
    };
    Ok((counts, swap))
}

/// Total and available physical memory in MiB, without swap history (one-off reads such as doctor).
pub(super) fn physical_memory_mb() -> Result<(u64, u64)> {
    let (counts, _) = read_vm(None)?;
    Ok((mib(counts.total_bytes), mib(available_bytes(&counts))))
}

/// `Cyberpunk2077` matches `cyberpunk2077`, `Cyberpunk2077.exe` in the config and the other way round.
fn name_matches(name: &str, wanted: &str) -> bool {
    let wanted = wanted.strip_suffix(".exe").or_else(|| wanted.strip_suffix(".EXE")).unwrap_or(wanted);
    let name = name.strip_suffix(".exe").unwrap_or(name);
    name.eq_ignore_ascii_case(wanted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn snapshot_is_sane() {
        let mut probe = Probe::new(&Config::default()).unwrap();
        let snap = probe.snapshot().unwrap();
        assert!(snap.ram_total_mb > 1024, "{snap:?}");
        assert!(snap.ram_available_mb > 0 && snap.ram_available_mb <= snap.ram_total_mb, "{snap:?}");
        assert_eq!(snap.logical_cpus as usize, std::thread::available_parallelism().unwrap().get());
        if let Some(gpu) = &snap.gpu {
            assert!(gpu.info.integrated, "{gpu:?}");
        }
    }

    fn counts() -> VmCounts {
        // 24 GiB, 16 KiB pages: 1 GiB free, 6 GiB inactive of which 4 GiB is file cache, 0.5 GiB purgeable.
        let gib = |g: f64| (g * 1024.0 * 1024.0 * 1024.0 / 16384.0) as u64;
        VmCounts {
            free: gib(1.0),
            inactive: gib(6.0),
            purgeable: gib(0.5),
            file_backed: gib(4.0),
            page_size: 16384,
            total_bytes: 24 << 30,
            level_percent: Some(80),
            swap_growth_bytes: 0,
        }
    }

    #[test]
    fn available_counts_only_cheap_pages() {
        // 1 + 0.5 + 4 = 5.5 GiB cheap; admission subtracts `ram.margin_percent` itself.
        let a = available_bytes(&counts()) as f64 / (1u64 << 30) as f64;
        assert!((a - 5.5).abs() < 0.01, "{a}");
    }

    #[test]
    fn file_cache_is_limited_by_inactive() {
        let mut v = counts();
        v.file_backed = u64::MAX / 1_000_000;
        // 1 + 0.5 + 6 = 7.5 GiB
        let a = available_bytes(&v) as f64 / (1u64 << 30) as f64;
        assert!((a - 7.5).abs() < 0.01, "{a}");
    }

    #[test]
    fn swap_growth_reduces_available() {
        let mut v = counts();
        let base = available_bytes(&v);
        v.swap_growth_bytes = 1 << 30;
        assert_eq!(available_bytes(&v), base - (1 << 30));
        v.swap_growth_bytes = u64::MAX;
        assert_eq!(available_bytes(&v), 0);
    }

    #[test]
    fn low_memory_level_caps_available() {
        let mut v = counts();
        v.level_percent = Some(20); // 20 % of 24 GiB = 4.8 GiB
        let a = available_bytes(&v) as f64 / (1u64 << 30) as f64;
        assert!((a - 4.8).abs() < 0.01, "{a}");
        v.level_percent = Some(0);
        assert_eq!(available_bytes(&v), 0);
        v.level_percent = None;
        assert!(available_bytes(&v) > 4 << 30);
    }

    #[test]
    fn swap_growth_is_seen_between_reads() {
        let (_, swap) = read_vm(None).unwrap();
        let (c, _) = read_vm(swap.map(|s| s.saturating_sub(1 << 30))).unwrap();
        // Only meaningful when at least 1 GiB of swap is in use, so the made-up earlier value is real.
        if swap.is_some_and(|s| s >= 1 << 30) {
            assert!(c.swap_growth_bytes >= 1 << 30, "{c:?}");
        }
    }

    #[test]
    fn overrides_apply() {
        let mut cfg = Config::default();
        cfg.ram.total_override_mb = Some(2048);
        let snap = Probe::new(&cfg).unwrap().snapshot().unwrap();
        assert_eq!(snap.ram_total_mb, 2048);
        assert!(snap.ram_available_mb <= 2048);
    }

    #[test]
    fn game_by_process_name() {
        let me = entries().into_iter().find(|p| p.pid == std::process::id()).unwrap();
        let mut cfg = Config::default();
        cfg.gpu.game_processes = vec![format!("{}.EXE", me.name.to_uppercase())];
        let mut probe = Probe::new(&cfg).unwrap();
        assert_eq!(probe.detect_game(&[]).unwrap().map(|s| s.to_lowercase()), Some(me.name.to_lowercase()));
        // Other copies of this test binary may run in parallel; exclude them all.
        let same: Vec<u32> = entries().into_iter().filter(|p| p.name == me.name).map(|p| p.pid).collect();
        assert!(same.contains(&std::process::id()));
        assert_eq!(probe.detect_game(&same).unwrap(), None);
    }

    #[test]
    fn game_by_gpu_threshold_never_picks_rigsem_or_excluded() {
        let mut cfg = Config::default();
        cfg.gpu.game_gpu_threshold_percent = 0.000_001;
        let mut probe = Probe::new(&cfg).unwrap();
        // The first check only takes the baseline.
        assert_eq!(probe.detect_game(&[]).unwrap(), None);
        let Some((was, _)) = probe.gpu_seen.clone() else {
            eprintln!("no AGXDeviceUserClient on this machine (only names count)");
            return;
        };
        // Inside the window nothing is judged and the baseline stays.
        std::thread::sleep(Duration::from_millis(100));
        assert_eq!(probe.detect_game(&[]).unwrap(), None);
        assert_eq!(probe.gpu_seen.as_ref().map(|g| g.0), Some(was));
        // Close the window without waiting for it.
        probe.gpu_seen.as_mut().unwrap().0 = was.checked_sub(GPU_WINDOW).unwrap();
        // Whatever uses the GPU now (or nothing), the window server and this process never count.
        let name = probe.detect_game(&[]).unwrap();
        assert!(name.as_ref().is_none_or(|n| !n.eq_ignore_ascii_case("WindowServer")), "{name:?}");
        assert!(probe.gpu_game.as_ref().is_none_or(|(pid, _)| *pid != std::process::id()), "{:?}", probe.gpu_game);
        cfg.gpu.game_gpu_threshold_percent = 0.0;
        assert_eq!(Probe::new(&cfg).unwrap().detect_game(&[]).unwrap(), None);
    }

    fn proc_named(pid: u32, name: &str) -> ProcessEntry {
        ProcessEntry { pid, ppid: 1, start_time: 1, name: name.into(), zombie: false }
    }

    #[test]
    fn busiest_ignores_new_pids_rigsem_and_the_window_server() {
        let own = std::process::id();
        let procs = [proc_named(10, "Game"), proc_named(11, "WindowServer"), proc_named(12, "Other")];
        let prev = HashMap::from([(10, 0), (11, 0), (12, 0), (own, 0)]);
        // Over 1000 ns: 60 %, 90 %, 10 %, 100 % (rigsem itself), and PID 13, missing from `prev`.
        let now = HashMap::from([(10, 600), (11, 900), (12, 100), (own, 1000), (13, 1000)]);
        assert_eq!(busiest(&now, &prev, 1000, 5.0, &[], &procs), Some((10, "Game".to_string())));
        assert_eq!(busiest(&now, &prev, 1000, 5.0, &[10], &procs), Some((12, "Other".to_string())));
        assert_eq!(busiest(&now, &prev, 1000, 50.0, &[10], &procs), None);
        // A busy PID that is not in the process list is named by its PID.
        let prev = HashMap::from([(14, 0)]);
        assert_eq!(busiest(&HashMap::from([(14, 500)]), &prev, 1000, 5.0, &[], &procs), Some((14, "pid 14".to_string())));
    }

    #[test]
    fn baseline_keeps_running_pids_the_walk_missed() {
        let procs = [proc_named(1, "a"), proc_named(2, "b")];
        let prev = HashMap::from([(1, 40), (2, 30), (3, 20)]);
        // PID 1 keeps the new value, 2 (missed but running) keeps its old one, 3 (gone) is dropped.
        assert_eq!(merge_baseline(HashMap::from([(1, 50)]), Some(prev), &procs), HashMap::from([(1, 50), (2, 30)]));
        assert_eq!(merge_baseline(HashMap::from([(1, 50)]), None, &procs), HashMap::from([(1, 50)]));
    }

    #[test]
    fn swap_history_is_bounded() {
        let mut probe = Probe::new(&Config::default()).unwrap();
        for _ in 0..SWAP_SNAPSHOTS + 3 {
            probe.snapshot().unwrap();
        }
        assert!(probe.swap_seen.len() <= SWAP_SNAPSHOTS, "{:?}", probe.swap_seen);
    }

    #[test]
    fn name_matching() {
        assert!(name_matches("GTA5", "gta5.exe"));
        assert!(name_matches("GTA5", "GTA5"));
        assert!(!name_matches("GTA5", "GTA"));
    }
}
