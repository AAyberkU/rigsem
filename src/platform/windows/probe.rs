//! Machine snapshot (RAM, CPUs, selected GPU) and game detection.

use super::gpu::{self, ADAPTER_DEDICATED, EngineCounters};
use super::pdh::{Counter, Query};
use super::process::{ProcessEntry, process_entries};
use super::{mib, mib_f64};
use crate::config::Config;
use crate::types::{GpuInfo, GpuSnapshot, SystemSnapshot};
use anyhow::{Context, Result};
use std::path::Path;
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
use windows::Win32::System::Threading::{ALL_PROCESSOR_GROUPS, GetActiveProcessorCount};

/// Processes that drive the 3D engine for the desktop itself, never a game.
const NEVER_GAMES: &[&str] = &["dwm.exe"];

/// Holds the selected adapter and open counters between calls; cheap to reuse.
pub struct Probe {
    ram_total_override_mb: Option<u64>,
    vram_total_override_mb: Option<u64>,
    gpu: Option<GpuInfo>,
    adapter_memory: Option<AdapterMemory>,
    games: GameDetector,
}

/// `\GPU Adapter Memory(*)\Dedicated Usage`, kept open.
struct AdapterMemory {
    query: Query,
    dedicated: Counter,
}

impl AdapterMemory {
    fn open() -> Result<Self> {
        let query = Query::open()?;
        let dedicated = query.add(ADAPTER_DEDICATED)?;
        Ok(Self { query, dedicated })
    }

    fn used_mb(&self, adapter: &str) -> Result<u64> {
        self.query.collect()?;
        Ok(mib_f64(gpu::adapter_bytes(&self.query.read(&self.dedicated)?, adapter)))
    }
}

impl Probe {
    pub fn new(cfg: &Config) -> Result<Probe> {
        let gpu = gpu::list_gpus().ok().and_then(|all| gpu::select(all, cfg.vram.adapter.as_deref()));
        gpu::remember_selected(gpu.as_ref().map(|g| g.adapter_id.as_str()));
        let adapter_memory = gpu.as_ref().and_then(|_| AdapterMemory::open().ok());
        Ok(Probe {
            ram_total_override_mb: cfg.ram.total_override_mb,
            vram_total_override_mb: cfg.vram.total_override_mb,
            gpu,
            adapter_memory,
            games: GameDetector::new(&cfg.gpu.game_processes, cfg.gpu.game_gpu_threshold_percent),
        })
    }

    pub fn snapshot(&mut self) -> Result<SystemSnapshot> {
        let (total, available) = physical_memory_mb()?;
        let (ram_total_mb, ram_available_mb) = match self.ram_total_override_mb {
            Some(cap) => (cap, available.min(cap)),
            None => (total, available),
        };
        Ok(SystemSnapshot {
            ram_total_mb,
            ram_available_mb,
            logical_cpus: logical_cpus(),
            gpu: self.gpu_snapshot(),
            power: Default::default(),
        })
    }

    fn gpu_snapshot(&self) -> Option<GpuSnapshot> {
        let mut info = self.gpu.clone()?;
        if let Some(total) = self.vram_total_override_mb {
            info.dedicated_total_mb = total;
        }
        // Without the counter the adapter still exists; usage then reads as 0.
        let dedicated_used_mb = self.adapter_memory.as_ref().and_then(|m| m.used_mb(&info.adapter_id).ok()).unwrap_or(0);
        Some(GpuSnapshot { info, dedicated_used_mb })
    }

    /// Name of a running game, or None. `exclude` = PIDs of rigsem jobs (never a game).
    pub fn detect_game(&mut self, exclude: &[u32]) -> Result<Option<String>> {
        let adapter = self.gpu.as_ref().map(|g| g.adapter_id.as_str());
        self.games.detect(exclude, adapter)
    }
}

fn physical_memory_mb() -> Result<(u64, u64)> {
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: `status` is a valid MEMORYSTATUSEX with dwLength set.
    unsafe { GlobalMemoryStatusEx(&mut status) }.context("GlobalMemoryStatusEx")?;
    Ok((mib(status.ullTotalPhys), mib(status.ullAvailPhys)))
}

/// Logical processors across every processor group.
pub(super) fn logical_cpus() -> u32 {
    // SAFETY: plain FFI call without pointers.
    let n = unsafe { GetActiveProcessorCount(ALL_PROCESSOR_GROUPS) };
    if n > 0 { n } else { std::thread::available_parallelism().map_or(1, |n| n.get() as u32) }
}

struct GameDetector {
    names: Vec<String>,
    threshold_percent: f32,
    /// Opened on first use; None after a failed open (detection by utilisation then stays off).
    engines: Option<EngineCounters>,
    engines_tried: bool,
}

impl GameDetector {
    fn new(names: &[String], threshold_percent: f32) -> Self {
        let names = names.iter().map(|n| n.trim().to_string()).filter(|n| !n.is_empty()).collect();
        Self { names, threshold_percent, engines: None, engines_tried: false }
    }

    fn detect(&mut self, exclude: &[u32], adapter: Option<&str>) -> Result<Option<String>> {
        let mut processes = None;
        if !self.names.is_empty() {
            let procs = processes.insert(process_entries()?);
            let hit = procs
                .iter()
                .find(|p| !exclude.contains(&p.pid) && self.names.iter().any(|wanted| image_matches(&p.image, wanted)));
            if let Some(p) = hit {
                return Ok(Some(p.image.clone()));
            }
        }
        if self.threshold_percent <= 0.0 || adapter.is_none() {
            return Ok(None);
        }
        // Utilisation counters are best effort: a failure means "no game seen".
        let Some(by_pid) = self.engines().and_then(|e| e.three_d_by_process(adapter).ok().flatten()) else {
            return Ok(None);
        };
        let own = std::process::id();
        let mut busy: Vec<(u32, f64)> = by_pid
            .into_iter()
            .filter(|&(pid, util)| util >= f64::from(self.threshold_percent) && pid != own && !exclude.contains(&pid))
            .collect();
        if busy.is_empty() {
            return Ok(None);
        }
        busy.sort_by(|a, b| b.1.total_cmp(&a.1));
        let procs: Vec<ProcessEntry> = match processes {
            Some(p) => p,
            None => process_entries()?,
        };
        let name_of = |pid: u32| procs.iter().find(|p| p.pid == pid).map(|p| p.image.clone());
        Ok(busy
            .into_iter()
            .map(|(pid, _)| name_of(pid).unwrap_or_else(|| format!("pid {pid}")))
            .find(|name| !NEVER_GAMES.iter().any(|n| name.eq_ignore_ascii_case(n))))
    }

    fn engines(&mut self) -> Option<&mut EngineCounters> {
        if !self.engines_tried {
            self.engines_tried = true;
            self.engines = EngineCounters::open().ok();
        }
        self.engines.as_mut()
    }
}

/// `GTA5.exe` matches `gta5.exe` and `GTA5`.
fn image_matches(image: &str, wanted: &str) -> bool {
    image.eq_ignore_ascii_case(wanted)
        || Path::new(image).file_stem().and_then(|s| s.to_str()).is_some_and(|stem| stem.eq_ignore_ascii_case(wanted))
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
        assert!(snap.logical_cpus >= 1);
        assert_eq!(snap.logical_cpus as usize, std::thread::available_parallelism().unwrap().get());
        // Any GPU: only check consistency, not the size of a particular card.
        if let Some(gpu) = &snap.gpu {
            assert!(gpu.info.adapter_id.starts_with("luid_0x"), "{gpu:?}");
            if gpu.info.name.contains("NVIDIA") {
                assert!(!gpu.info.integrated, "{gpu:?}");
                assert!((1..=262_144).contains(&gpu.info.dedicated_total_mb), "{gpu:?}");
                assert!(gpu.dedicated_used_mb > 0, "PDH adapter counter: {gpu:?}");
            }
        }
        eprintln!("snapshot: {snap:?}");
    }

    #[test]
    fn overrides_apply() {
        let mut cfg = Config::default();
        cfg.ram.total_override_mb = Some(2048);
        cfg.vram.total_override_mb = Some(1000);
        let snap = Probe::new(&cfg).unwrap().snapshot().unwrap();
        assert_eq!(snap.ram_total_mb, 2048);
        assert!(snap.ram_available_mb <= 2048);
        if let Some(gpu) = snap.gpu {
            assert_eq!(gpu.info.dedicated_total_mb, 1000);
        }
    }

    #[test]
    fn game_by_process_name() {
        let exe = std::env::current_exe().unwrap();
        let image = exe.file_name().unwrap().to_string_lossy().to_string();
        let mut cfg = Config::default();
        cfg.gpu.game_processes = vec![image.to_uppercase()];
        cfg.gpu.game_gpu_threshold_percent = 0.0;
        let mut probe = Probe::new(&cfg).unwrap();
        assert_eq!(probe.detect_game(&[]).unwrap().map(|s| s.to_lowercase()), Some(image.to_lowercase()));
        // Other copies of this test binary may run in parallel; exclude them all. Job tests start
        // new copies (`hog_helper`) at any time, and one that starts between the two snapshots
        // is found, so take a few tries.
        let found = (0..5)
            .map(|_| {
                let same: Vec<u32> = process_entries()
                    .unwrap()
                    .into_iter()
                    .filter(|p| p.image.eq_ignore_ascii_case(&image))
                    .map(|p| p.pid)
                    .collect();
                assert!(same.contains(&std::process::id()));
                probe.detect_game(&same).unwrap()
            })
            .find(Option::is_none);
        assert_eq!(found, Some(None));
    }

    #[test]
    fn game_by_gpu_needs_two_collections() {
        let mut cfg = Config::default();
        cfg.gpu.game_gpu_threshold_percent = 100.0;
        let mut probe = Probe::new(&cfg).unwrap();
        assert_eq!(probe.detect_game(&[]).unwrap(), None);
        // Second call reads real utilisation; nothing normally sits at 100 % 3D.
        let _ = probe.detect_game(&[]).unwrap();
    }

    #[test]
    fn image_name_matching() {
        assert!(image_matches("GTA5.exe", "gta5.exe"));
        assert!(image_matches("GTA5.exe", "GTA5"));
        assert!(!image_matches("GTA5.exe", "GTA"));
    }
}
