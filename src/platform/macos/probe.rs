//! Machine snapshot (RAM, CPUs, the Apple GPU) and game detection.

use super::doctor::apple_gpu;
use super::process::entries;
use super::gpu;
use super::{logical_cpus, mib, sysctl_u64};
use crate::config::Config;
use crate::types::{GpuInfo, GpuSnapshot, SystemSnapshot};
use anyhow::{Result, bail};

/// Holds the config values the snapshot needs; cheap to reuse.
pub struct Probe {
    ram_total_override_mb: Option<u64>,
    vram_total_override_mb: Option<u64>,
    gpu: Option<GpuInfo>,
    games: Vec<String>,
}

impl Probe {
    pub fn new(cfg: &Config) -> Result<Probe> {
        Ok(Probe {
            ram_total_override_mb: cfg.ram.total_override_mb,
            vram_total_override_mb: cfg.vram.total_override_mb,
            gpu: apple_gpu(),
            games: cfg.gpu.game_processes.iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect(),
        })
    }

    pub fn snapshot(&mut self) -> Result<SystemSnapshot> {
        let (total, available) = physical_memory_mb()?;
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
        Ok(SystemSnapshot { ram_total_mb, ram_available_mb, logical_cpus: logical_cpus(), gpu })
    }

    /// Name of a running game (a process name from `gpu.game_processes`), or None.
    /// `exclude` = PIDs of rigsem jobs (never a game). GPU utilisation is not used (it is machine-wide).
    pub fn detect_game(&mut self, exclude: &[u32]) -> Result<Option<String>> {
        if self.games.is_empty() {
            return Ok(None);
        }
        Ok(entries()
            .into_iter()
            .find(|p| !exclude.contains(&p.pid) && self.games.iter().any(|w| name_matches(&p.name, w)))
            .map(|p| p.name))
    }
}

/// Total and available physical memory in MiB.
///
/// Available = free + inactive pages, the usual definition for macOS (the same as psutil's). The
/// kernel reclaims inactive pages (file cache, idle app memory) without a hard stall; active and
/// wired pages and the compressor are in use.
pub(super) fn physical_memory_mb() -> Result<(u64, u64)> {
    let Some(total) = sysctl_u64("hw.memsize") else { bail!("sysctl hw.memsize failed") };
    let page = sysctl_u64("vm.pagesize").filter(|&p| p > 0).unwrap_or(16_384);
    let mut stats = std::mem::MaybeUninit::<libc::vm_statistics64>::zeroed();
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: `stats` is a vm_statistics64 and `count` holds its size in 32-bit words.
    let rc = unsafe {
        libc::host_statistics64(libc::mach_host_self(), libc::HOST_VM_INFO64, stats.as_mut_ptr().cast(), &mut count)
    };
    if rc != 0 {
        bail!("host_statistics64 failed ({rc})");
    }
    // SAFETY: the call succeeded and filled the struct.
    let s = unsafe { stats.assume_init() };
    let pages = u64::from(s.free_count) + u64::from(s.inactive_count);
    let available = (pages * page).min(total);
    Ok((mib(total), mib(available)))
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
    fn name_matching() {
        assert!(name_matches("GTA5", "gta5.exe"));
        assert!(name_matches("GTA5", "GTA5"));
        assert!(!name_matches("GTA5", "GTA"));
    }
}
