//! GPU adapters and their use, without root.
//!
//! - NVIDIA (proprietary driver): NVML (`nvml.rs`) for name, memory, per-process memory and
//!   per-process utilisation. The driver has no DRM fdinfo statistics.
//! - AMD (amdgpu): sysfs `mem_info_vram_total` / `mem_info_vram_used` for the adapter, and DRM
//!   fdinfo (`/proc/<pid>/fdinfo/<fd>` of open `/dev/dri/*` files: `drm-resident-vram`,
//!   `drm-engine-<name>` busy time in ns) per process. APUs are told apart with the
//!   `AMDGPU_INFO_DEV_INFO` ioctl (`AMDGPU_IDS_FLAGS_FUSION`).
//! - Intel integrated GPUs (i915, xe at PCI 00:02.0) are listed as integrated without dedicated
//!   memory; their busy time comes from DRM fdinfo where the driver reports it in ns.
//!
//! A laptop's discrete GPU that is runtime-suspended (`power/runtime_status`) is not queried
//! while it sleeps, so it is not woken up. While every NVIDIA GPU is runtime-suspended rigsem does
//! not call NVML at all (`nvmlInit` opens the device files, which would wake the GPU): the adapter
//! is listed from sysfs, with its memory size unknown until it is awake. "Asleep" also covers a
//! GPU on its way into or out of suspend (`asleep`). A job's GPU use is unmeasured until rigsem
//! measures it with the GPU awake (a job that starts GPU work wakes it); a GPU that sleeps right
//! after a measurement is a measured 0 %, as nothing can be using it.

use super::{mib, nvml, read};
use crate::types::GpuInfo;
use anyhow::Result;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// Adapters reporting less dedicated memory than this are integrated (fallback when the APU
/// ioctl is unavailable; same rule as on Windows).
const INTEGRATED_BELOW_MB: u64 = 512;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Vendor {
    Nvidia,
    Amd,
    Intel,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) struct Adapter {
    pub info: GpuInfo,
    /// PCI slot, e.g. `0000:01:00.0`.
    pub slot: String,
    pub vendor: Vendor,
}

pub fn list_gpus() -> Result<Vec<GpuInfo>> {
    Ok(adapters().into_iter().map(|a| a.info).collect())
}

/// `adapter_id` of a GPU: its PCI slot.
fn adapter_id(slot: &str) -> String {
    format!("pci-{slot}")
}

/// Every GPU rigsem can measure: NVIDIA GPUs through NVML, then AMD and Intel DRM devices.
pub(super) fn adapters() -> Vec<Adapter> {
    let mut out: Vec<Adapter> = Vec::new();
    if nvml::available() && nvidia_asleep() {
        // NVML would wake the GPU. sysfs gives the slot and PCI id; name and memory come once it is awake.
        for slot in nvidia_pci_slots() {
            let device = read(format!("/sys/bus/pci/devices/{slot}/device")).unwrap_or_default();
            let info = GpuInfo {
                name: format!("NVIDIA GPU 10DE:{}", device.trim().trim_start_matches("0x").to_uppercase()),
                adapter_id: adapter_id(&slot),
                dedicated_total_mb: 0,
                integrated: false,
            };
            out.push(Adapter { info, slot, vendor: Vendor::Nvidia });
        }
    } else if let Some(s) = nvml::session() {
        for d in s.devices() {
            let info = GpuInfo {
                name: d.name,
                adapter_id: adapter_id(&d.slot),
                dedicated_total_mb: mib(d.total_bytes),
                integrated: false,
            };
            out.push(Adapter { info, slot: d.slot, vendor: Vendor::Nvidia });
        }
    }
    for card in drm_cards() {
        if out.iter().any(|a| a.slot == card.slot) {
            continue;
        }
        let adapter = match card.driver.as_str() {
            "amdgpu" => {
                let total_mb = read_u64(&card.device.join("mem_info_vram_total")).map_or(0, mib);
                let integrated = amd_is_apu(&card).unwrap_or(total_mb < INTEGRATED_BELOW_MB);
                let name = amd_name(&card);
                Adapter {
                    info: GpuInfo { name, adapter_id: adapter_id(&card.slot), dedicated_total_mb: total_mb, integrated },
                    slot: card.slot,
                    vendor: Vendor::Amd,
                }
            }
            // Intel integrated graphics always sit at 00:02.0; discrete Intel GPUs are not supported yet.
            "i915" | "xe" if card.slot.ends_with(":00:02.0") => Adapter {
                info: GpuInfo {
                    name: format!("Intel GPU {}", card.pci_id),
                    adapter_id: adapter_id(&card.slot),
                    dedicated_total_mb: 0,
                    integrated: true,
                },
                slot: card.slot,
                vendor: Vendor::Intel,
            },
            _ => continue,
        };
        out.push(adapter);
    }
    out
}

/// The adapter whose name contains `wanted` (case-insensitive), else a discrete one before an
/// integrated one, then the one with the most dedicated memory. Discrete first keeps the choice
/// the same while a sleeping NVIDIA GPU's memory size is unknown (listed as 0).
pub(super) fn select(adapters: Vec<Adapter>, wanted: Option<&str>) -> Option<Adapter> {
    let wanted = wanted.map(str::trim).filter(|w| !w.is_empty()).map(str::to_lowercase);
    if let Some(w) = &wanted
        && let Some(hit) = adapters.iter().find(|a| a.info.name.to_lowercase().contains(w.as_str()))
    {
        return Some(hit.clone());
    }
    adapters.into_iter().max_by_key(|a| (!a.info.integrated, a.info.dedicated_total_mb))
}

/// An NVIDIA adapter listed while it slept has no name or memory size yet. Once it is awake,
/// NVML fills them in; while it still sleeps this is one sysfs read.
pub(super) fn fill_in(a: &mut Adapter) {
    if a.vendor != Vendor::Nvidia || a.info.dedicated_total_mb > 0 || asleep(&a.slot) {
        return;
    }
    if let Some(d) = nvml::session().and_then(|s| s.device_info(&a.slot)) {
        a.info.name = d.name;
        a.info.dedicated_total_mb = mib(d.total_bytes);
    }
}

// The adapter chosen by the first `Probe` of this process, so a later `Job` measures the same
// adapter. `Job::spawn` gets no config, so without a Probe it falls back to the default choice.
static SELECTED: OnceLock<Option<Adapter>> = OnceLock::new();

pub(super) fn remember_selected(adapter: Option<&Adapter>) {
    let _ = SELECTED.set(adapter.cloned());
}

pub(super) fn selected() -> Option<Adapter> {
    SELECTED.get_or_init(|| select(adapters(), None)).clone()
}

/// One `/sys/class/drm/cardN` device.
#[derive(Debug, Clone)]
pub(super) struct DrmCard {
    pub slot: String,
    pub driver: String,
    /// `vendor:device`, e.g. `1002:15BF`.
    pub pci_id: String,
    /// The PCI device directory in sysfs.
    pub device: PathBuf,
}

pub(super) fn drm_cards() -> Vec<DrmCard> {
    let Ok(dir) = std::fs::read_dir("/sys/class/drm") else { return Vec::new() };
    let mut cards: Vec<(u32, DrmCard)> = dir
        .filter_map(|e| {
            let name = e.ok()?.file_name().into_string().ok()?;
            let n: u32 = name.strip_prefix("card")?.parse().ok()?;
            let device = Path::new("/sys/class/drm").join(&name).join("device");
            let uevent = read(device.join("uevent"))?;
            let field = |k: &str| uevent.lines().find_map(|l| l.strip_prefix(k)).map(str::to_string);
            let card = DrmCard {
                slot: field("PCI_SLOT_NAME=")?.to_lowercase(),
                driver: field("DRIVER=")?,
                pci_id: field("PCI_ID=").unwrap_or_default(),
                device,
            };
            Some((n, card))
        })
        .collect();
    cards.sort_by_key(|(n, _)| *n);
    cards.into_iter().map(|(_, c)| c).collect()
}

fn read_u64(path: &Path) -> Option<u64> {
    read(path)?.trim().parse().ok()
}

/// The PCI devices in sysfs.
const PCI_DEVICES: &str = "/sys/bus/pci/devices";

/// Is the PCI device not plainly awake, so rigsem leaves it alone? Its runtime power state
/// (`power/runtime_status`) is `suspended` (a sleeping laptop dGPU), or on the way there or back
/// (`suspending`, `resuming`), or `error`. Querying it then, for instance with `nvmlInit`, could
/// wake it again. `active`, `unsupported` and no file at all (no runtime power management) are
/// awake. Reading this never wakes the device.
pub(super) fn asleep(slot: &str) -> bool {
    asleep_in(Path::new(PCI_DEVICES), slot)
}

/// `asleep` for the PCI device directory `root/<slot>` (tests use a directory of their own).
fn asleep_in(root: &Path, slot: &str) -> bool {
    asleep_status(read(root.join(slot).join("power").join("runtime_status")).as_deref())
}

/// `asleep` for the text of `power/runtime_status` (None: no such file).
fn asleep_status(status: Option<&str>) -> bool {
    status.is_some_and(|s| !matches!(s.trim(), "active" | "unsupported"))
}

/// PCI slots of the NVIDIA display controllers (vendor 0x10de, class 0x03xxxx) in sysfs.
pub(super) fn nvidia_pci_slots() -> Vec<String> {
    let Ok(dir) = std::fs::read_dir(PCI_DEVICES) else { return Vec::new() };
    let mut slots: Vec<String> = dir
        .filter_map(Result::ok)
        .filter(|e| {
            let field = |name: &str| read(e.path().join(name)).unwrap_or_default();
            field("vendor").trim() == "0x10de" && field("class").trim().starts_with("0x03")
        })
        .filter_map(|e| e.file_name().into_string().ok())
        .map(|s| s.to_lowercase())
        .collect();
    slots.sort();
    slots
}

/// Is every NVIDIA GPU asleep (`asleep`: runtime-suspended or changing state), and is there one?
/// Then NVML is left alone.
pub(super) fn nvidia_asleep() -> bool {
    let slots = nvidia_pci_slots();
    !slots.is_empty() && slots.iter().all(|s| asleep(s))
}

/// Is runtime power management off for every NVIDIA GPU (`power/control` is not `auto`)? Such a
/// GPU never suspends, so an NVML session may stay open.
pub(super) fn nvidia_always_on() -> bool {
    let slots = nvidia_pci_slots();
    !slots.is_empty()
        && slots.iter().all(|s| read(format!("/sys/bus/pci/devices/{s}/power/control")).is_some_and(|c| c.trim() != "auto"))
}

/// A readable name for an amdgpu device: the board's `product_name` in sysfs when the driver
/// fills it, else libdrm's `amdgpu.ids` table (device and revision), else `AMD GPU 1002:15BF`.
fn amd_name(card: &DrmCard) -> String {
    read(card.device.join("product_name"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            let device = card.pci_id.split_once(':')?.1;
            let revision = read(card.device.join("revision"))?;
            amdgpu_ids_name(&read("/usr/share/libdrm/amdgpu.ids")?, device, revision.trim().trim_start_matches("0x"))
        })
        .unwrap_or_else(|| format!("AMD GPU {}", card.pci_id))
}

/// The name for `device` and `revision` (hex) in the text of libdrm's `amdgpu.ids`, whose lines
/// read `15BF,\tC1,\tAMD Radeon 780M` (plus `#` comments and a version line).
fn amdgpu_ids_name(ids: &str, device: &str, revision: &str) -> Option<String> {
    let hex = |s: &str| u32::from_str_radix(s.trim(), 16).ok();
    let (device, revision) = (hex(device)?, hex(revision)?);
    ids.lines().find_map(|line| {
        let mut f = line.splitn(3, ',');
        let (d, r, name) = (hex(f.next()?)?, hex(f.next()?)?, f.next()?.trim());
        (d == device && r == revision && !name.is_empty()).then(|| name.to_string())
    })
}

/// Does the amdgpu device share system memory (an APU)? Asks the driver through the render node
/// with `AMDGPU_INFO_DEV_INFO`. A runtime-suspended device is a discrete GPU (and opening it
/// would wake it). None when the question cannot be asked.
fn amd_is_apu(card: &DrmCard) -> Option<bool> {
    if asleep(&card.slot) {
        return Some(false);
    }
    let node = render_node(&card.device)?;
    // The query needs no write access; read-write is only tried if a read-only open is refused.
    let open = |write: bool| std::fs::OpenOptions::new().read(true).write(write).open(&node).ok();
    let flags = open(false).and_then(|f| amdgpu_ids_flags(&f)).or_else(|| amdgpu_ids_flags(&open(true)?))?;
    Some(flags & AMDGPU_IDS_FLAGS_FUSION != 0)
}

/// `/dev/dri/renderD<n>` of a PCI device.
fn render_node(device: &Path) -> Option<PathBuf> {
    let want = std::fs::canonicalize(device).ok()?;
    std::fs::read_dir("/sys/class/drm").ok()?.filter_map(Result::ok).find_map(|e| {
        let name = e.file_name().into_string().ok()?;
        name.starts_with("renderD").then_some(())?;
        (std::fs::canonicalize(e.path().join("device")).ok()? == want).then(|| PathBuf::from("/dev/dri").join(name))
    })
}

/// From `<drm/amdgpu_drm.h>`.
const AMDGPU_INFO_DEV_INFO: u32 = 0x16;
const AMDGPU_IDS_FLAGS_FUSION: u64 = 0x1;
/// Offset of `ids_flags` in `struct drm_amdgpu_info_device`.
const IDS_FLAGS_OFFSET: usize = 136;

/// `struct drm_amdgpu_info` for a plain query.
#[repr(C)]
struct AmdgpuInfo {
    return_pointer: u64,
    return_size: u32,
    query: u32,
    _union: [u64; 2],
}

/// `DRM_IOW(DRM_COMMAND_BASE + DRM_AMDGPU_INFO, struct drm_amdgpu_info)` with the generic ioctl
/// encoding (x86, ARM, RISC-V).
const DRM_IOCTL_AMDGPU_INFO: u64 = (1 << 30) | ((size_of::<AmdgpuInfo>() as u64) << 16) | ((b'd' as u64) << 8) | 0x45;

fn amdgpu_ids_flags(file: &std::fs::File) -> Option<u64> {
    use std::os::fd::AsRawFd;
    // The kernel copies at most `return_size` bytes; the struct is 448 bytes on current kernels.
    let mut dev = [0u8; 512];
    let mut req = AmdgpuInfo {
        return_pointer: dev.as_mut_ptr() as u64,
        return_size: dev.len() as u32,
        query: AMDGPU_INFO_DEV_INFO,
        _union: [0; 2],
    };
    // SAFETY: `req` is a valid drm_amdgpu_info whose return pointer covers `dev`, which outlives the call.
    let rc = unsafe { libc::ioctl(file.as_raw_fd(), DRM_IOCTL_AMDGPU_INFO as _, &mut req as *mut AmdgpuInfo) };
    (rc == 0).then(|| u64::from_ne_bytes(dev[IDS_FLAGS_OFFSET..IDS_FLAGS_OFFSET + 8].try_into().unwrap_or_default()))
}

/// Dedicated memory in use on the adapter by all processes, MiB.
pub(super) fn used_mb(a: &Adapter) -> u64 {
    match a.vendor {
        Vendor::Nvidia if asleep(&a.slot) => 0,
        Vendor::Nvidia => nvml::session().and_then(|s| s.device_info(&a.slot)).map_or(0, |d| mib(d.used_bytes)),
        Vendor::Amd => read_u64(&Path::new("/sys/bus/pci/devices").join(&a.slot).join("mem_info_vram_used")).map_or(0, mib),
        Vendor::Intel => 0,
    }
}

/// One DRM client (an open `/dev/dri` file) as its fdinfo describes it.
#[derive(Debug, Clone, Default, PartialEq)]
pub(super) struct DrmClient {
    pub pdev: String,
    pub id: u64,
    pub vram_bytes: u64,
    pub gtt_bytes: u64,
    /// Busy time per engine class, ns.
    pub engines: Vec<(String, u64)>,
}

/// `12 KiB`, `2 MiB`, `4096` (bytes).
fn size_bytes(value: &str) -> Option<u64> {
    let mut parts = value.split_whitespace();
    let n: u64 = parts.next()?.parse().ok()?;
    let unit = match parts.next() {
        None => 1,
        Some("KiB") => 1 << 10,
        Some("MiB") => 1 << 20,
        Some("GiB") => 1 << 30,
        Some(_) => return None,
    };
    Some(n * unit)
}

/// Parse the DRM part of one fdinfo file. None when it is not a DRM client with an id.
pub(super) fn parse_fdinfo(text: &str) -> Option<DrmClient> {
    let mut c = DrmClient::default();
    let (mut has_id, mut resident_vram, mut resident_gtt) = (false, None, None);
    let (mut memory_vram, mut memory_gtt) = (None, None);
    for line in text.lines() {
        let Some((key, value)) = line.split_once(':') else { continue };
        let (key, value) = (key.trim(), value.trim());
        match key {
            "drm-pdev" => c.pdev = value.to_lowercase(),
            "drm-client-id" => {
                c.id = value.parse().ok()?;
                has_id = true;
            }
            "drm-resident-vram" => resident_vram = size_bytes(value),
            "drm-memory-vram" => memory_vram = size_bytes(value),
            "drm-resident-gtt" => resident_gtt = size_bytes(value),
            "drm-memory-gtt" => memory_gtt = size_bytes(value),
            _ => {
                if let Some(engine) = key.strip_prefix("drm-engine-")
                    && !engine.starts_with("capacity-")
                    && let Some(ns) = value.strip_suffix("ns").and_then(|n| n.trim().parse().ok())
                {
                    c.engines.push((engine.to_string(), ns));
                }
            }
        }
    }
    c.vram_bytes = resident_vram.or(memory_vram).unwrap_or(0);
    c.gtt_bytes = resident_gtt.or(memory_gtt).unwrap_or(0);
    has_id.then_some(c)
}

/// The DRM clients that process `pid` holds on the device in PCI slot `slot`.
fn drm_clients(pid: u32, slot: &str) -> Vec<DrmClient> {
    let Ok(fds) = std::fs::read_dir(format!("/proc/{pid}/fd")) else { return Vec::new() };
    fds.filter_map(|e| {
        let e = e.ok()?;
        let target = std::fs::read_link(e.path()).ok()?;
        target.starts_with("/dev/dri/").then_some(())?;
        let text = read(format!("/proc/{pid}/fdinfo/{}", e.file_name().to_str()?))?;
        parse_fdinfo(&text).filter(|c| c.pdev == slot)
    })
    .collect()
}

fn now_us() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_micros() as u64)
}

/// GPU use of a set of processes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Usage {
    /// None: the members' GPU memory cannot be read (not the same as 0).
    pub vram_mb: Option<u64>,
    /// Busiest engine, summed over the processes, 0-100. NaN: not measurable.
    pub busy_percent: f32,
    /// Not measured because the GPU has slept since the tracker was made (`busy_percent` is NaN).
    /// The next measurement covers only the time since this call.
    pub asleep: bool,
}

impl Usage {
    fn measured(vram_mb: u64, busy_percent: f32) -> Usage {
        Usage { vram_mb: Some(vram_mb), busy_percent, asleep: false }
    }

    /// A sleeping GPU holds none of the members' memory (0, measured), but its busy % is not
    /// measured yet.
    fn asleep() -> Usage {
        Usage { vram_mb: Some(0), busy_percent: f32::NAN, asleep: true }
    }
}

/// Measures GPU use over time: keeps the previous engine counters between calls.
pub(super) struct Tracker {
    adapter: Adapter,
    last: Instant,
    /// NVML: samples older than this were already counted (µs since the Unix epoch).
    nvml_since_us: u64,
    /// DRM: busy ns per engine of each client at the previous call. None before the first call.
    prev: Option<HashMap<u64, Vec<(String, u64)>>>,
    /// NVIDIA: the previous call gave a finite busy %. Only then is a sleeping GPU a measured 0 %;
    /// otherwise (no call yet, or NVML gave no value while the GPU was awake) a 0 % would also
    /// cover time whose use is unknown, so a sleeping GPU is "not measured".
    measured_last: bool,
    /// The PCI devices in sysfs, where the GPU's runtime power state is read.
    pci_root: PathBuf,
}

impl Tracker {
    pub fn new(adapter: Adapter) -> Tracker {
        Tracker::with_pci_root(adapter, PathBuf::from(PCI_DEVICES))
    }

    fn with_pci_root(adapter: Adapter, pci_root: PathBuf) -> Tracker {
        Tracker { adapter, last: Instant::now(), nvml_since_us: now_us(), prev: None, measured_last: false, pci_root }
    }

    /// A tracker that reads the GPU's runtime power state below `pci_root` instead of sysfs.
    #[cfg(test)]
    pub(super) fn for_test(adapter: Adapter, pci_root: &Path) -> Tracker {
        Tracker::with_pci_root(adapter, pci_root.to_path_buf())
    }

    /// Is the tracked GPU asleep now (`asleep`)?
    fn gpu_asleep(&self) -> bool {
        asleep_in(&self.pci_root, &self.adapter.slot)
    }

    /// Wall time since the previous call, ns.
    fn tick(&mut self) -> u64 {
        let now = Instant::now();
        let wall = now.duration_since(self.last).as_nanos() as u64;
        self.last = now;
        wall
    }

    /// GPU memory and busy % of the processes `pids` together, since the previous call (or since
    /// the tracker was made, which `Job::spawn` does as the job starts).
    pub fn measure(&mut self, pids: &HashSet<u32>) -> Usage {
        let wall_ns = self.tick();
        if self.adapter.vendor == Vendor::Nvidia {
            return self.nvidia(pids);
        }
        let mut seen = HashSet::new();
        let clients: Vec<DrmClient> =
            pids.iter().flat_map(|&pid| drm_clients(pid, &self.adapter.slot)).filter(|c| seen.insert(c.id)).collect();
        // Unified memory: on an integrated GPU, GTT (system RAM mapped for the GPU) is GPU memory too.
        let integrated = self.adapter.info.integrated;
        let bytes: u64 = clients.iter().map(|c| c.vram_bytes + if integrated { c.gtt_bytes } else { 0 }).sum();
        let prev = self.prev.take().unwrap_or_default();
        // Clients new to this call started after the previous one (or after the job began): count from 0.
        let busy = drm_busy(&clients, &prev, wall_ns);
        self.prev = Some(clients.iter().map(|c| (c.id, c.engines.clone())).collect());
        Usage::measured(mib(bytes), busy)
    }

    /// Has a DRM baseline been taken (tests: a disabled game check must not take one).
    #[cfg(test)]
    pub(super) fn has_baseline(&self) -> bool {
        self.prev.is_some()
    }

    /// A sleeping GPU holds none of the members' memory: 0 VRAM, measured (its busy %: see
    /// `nvidia_step`). Without NVML or its process lists the members' memory is unknown (None),
    /// never 0, so the planner does not learn 0 VRAM from it.
    fn nvidia(&mut self, pids: &HashSet<u32>) -> Usage {
        let slot = self.adapter.slot.clone();
        let asleep = self.gpu_asleep();
        self.nvidia_step(asleep, |since_us| nvml_usage(&slot, pids, since_us))
    }

    /// One NVIDIA measurement, given whether the GPU is asleep now (`asleep`). `query` reads NVML
    /// for the samples newer than the given time (µs since the Unix epoch) and returns the usage
    /// and the newest sample's time; it is never called while the GPU sleeps, so this never wakes it.
    fn nvidia_step(&mut self, asleep: bool, query: impl FnOnce(u64) -> (Usage, Option<u64>)) -> Usage {
        if asleep {
            // NVML's samples before now were taken while the GPU slept: the next query starts here.
            self.nvml_since_us = now_us();
            // Nothing can use a sleeping GPU. Right after a measurement that is a measured 0 %.
            // Before the first one (the job has not woken the GPU yet), or after NVML gave no value,
            // it is no measurement: a 0 % would also cover the time whose use is unknown.
            return if self.measured_last { Usage::measured(0, 0.0) } else { Usage::asleep() };
        }
        let (usage, newest) = query(self.nvml_since_us);
        if let Some(newest) = newest {
            self.nvml_since_us = newest;
        }
        self.measured_last = usage.busy_percent.is_finite();
        usage
    }

    /// Busy % per process for every process on the adapter (game detection). None when NVML
    /// cannot tell. A DRM adapter always answers: the first call has no earlier counters, so it
    /// takes a baseline and measures over a window ([`FIRST_WINDOW`]); a one-off command
    /// or a fresh `rigsem run` then sees a game that is already running.
    pub fn busy_by_pid(&mut self) -> Option<HashMap<u32, f32>> {
        if self.adapter.vendor == Vendor::Nvidia {
            self.tick();
            if self.gpu_asleep() {
                self.nvml_since_us = now_us();
                return Some(HashMap::new());
            }
            let s = nvml::session()?;
            let (util, newest) = s.process_util(&self.adapter.slot, self.nvml_since_us)?;
            self.nvml_since_us = newest;
            return Some(util.into_iter().map(|(pid, u)| (pid, u.busiest().min(100.0))).collect());
        }
        let slot = self.adapter.slot.clone();
        Some(self.drm_busy_by_pid(|| scan_drm_clients(&slot), std::thread::sleep))
    }

    /// The DRM part of [`Tracker::busy_by_pid`]; `scan` and `pause` are injected for tests.
    fn drm_busy_by_pid(
        &mut self,
        mut scan: impl FnMut() -> HashMap<u32, Vec<DrmClient>>,
        pause: impl FnOnce(Duration),
    ) -> HashMap<u32, f32> {
        let baseline = |by_pid: &HashMap<u32, Vec<DrmClient>>| -> HashMap<u64, Vec<(String, u64)>> {
            by_pid.values().flatten().map(|c| (c.id, c.engines.clone())).collect()
        };
        if self.prev.is_none() {
            self.prev = Some(baseline(&scan()));
            self.tick();
            pause(FIRST_WINDOW);
        }
        let by_pid = scan();
        let wall_ns = self.tick();
        let prev = self.prev.replace(baseline(&by_pid)).unwrap_or_default();
        by_pid.into_iter().map(|(pid, clients)| (pid, drm_busy(&clients, &prev, wall_ns))).collect()
    }
}

/// How long the first DRM game check measures. The engine counters only tell a rate over a
/// window, and a shorter one lets a brief spike (a browser decoding a video) pass for a game.
const FIRST_WINDOW: Duration = Duration::from_millis(500);

/// Every process's DRM clients on the device in PCI slot `slot`, each client once.
fn scan_drm_clients(slot: &str) -> HashMap<u32, Vec<DrmClient>> {
    let mut seen = HashSet::new();
    let mut by_pid = HashMap::new();
    for pid in super::process::entries().into_iter().filter(|e| !e.zombie).map(|e| e.pid) {
        let clients: Vec<DrmClient> = drm_clients(pid, slot).into_iter().filter(|c| seen.insert(c.id)).collect();
        if !clients.is_empty() {
            by_pid.insert(pid, clients);
        }
    }
    by_pid
}

/// GPU memory and busy % of `pids` on the NVIDIA GPU in `slot` from NVML, with utilisation
/// samples newer than `since_us`, and the newest sample's time when NVML gave any.
/// Without NVML or its process lists the members' memory is unknown (None), never 0, so the
/// planner does not learn 0 VRAM from it.
fn nvml_usage(slot: &str, pids: &HashSet<u32>, since_us: u64) -> (Usage, Option<u64>) {
    let Some(s) = nvml::session() else {
        return (Usage { vram_mb: None, busy_percent: f32::NAN, asleep: false }, None);
    };
    let vram_mb = s.process_memory(slot).map(|memory| mib(pids.iter().filter_map(|p| memory.get(p)).sum()));
    let (busy, newest) = match s.process_util(slot, since_us) {
        Some((util, newest)) => {
            let mine: Vec<nvml::ProcessUtil> = pids.iter().filter_map(|p| util.get(p).copied()).collect();
            let sum = |f: fn(&nvml::ProcessUtil) -> f32| mine.iter().map(f).sum::<f32>();
            (sum(|u| u.sm).max(sum(|u| u.enc)).max(sum(|u| u.dec)).min(100.0), Some(newest))
        }
        None => (f32::NAN, None),
    };
    (Usage { vram_mb, busy_percent: busy, asleep: false }, newest)
}

/// Busiest engine of `clients` since `prev`, summed over the clients, as % of `wall_ns`.
/// NaN when the clients report no engine times at all (driver without fdinfo statistics);
/// 0 without clients.
fn drm_busy(clients: &[DrmClient], prev: &HashMap<u64, Vec<(String, u64)>>, wall_ns: u64) -> f32 {
    if clients.is_empty() {
        return 0.0;
    }
    if clients.iter().all(|c| c.engines.is_empty()) {
        return f32::NAN;
    }
    let mut per_engine: HashMap<&str, u64> = HashMap::new();
    for c in clients {
        let before = prev.get(&c.id);
        for (engine, ns) in &c.engines {
            let was = before.and_then(|b| b.iter().find(|(e, _)| e == engine)).map_or(0, |(_, n)| *n);
            *per_engine.entry(engine.as_str()).or_insert(0) += ns.saturating_sub(was);
        }
    }
    let busiest = per_engine.values().copied().max().unwrap_or(0);
    if wall_ns == 0 { 0.0 } else { (busiest as f64 * 100.0 / wall_ns as f64).min(100.0) as f32 }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    const AMD: &str = "pos:\t0\nflags:\t02100002\ndrm-driver:\tamdgpu\ndrm-client-id:\t51\ndrm-pdev:\t0000:05:00.0\n\
        drm-total-vram:\t165508 KiB\ndrm-resident-vram:\t101508 KiB\ndrm-resident-gtt:\t88632 KiB\n\
        drm-memory-vram:\t101508 KiB\ndrm-memory-gtt: \t88632 KiB\ndrm-engine-gfx:\t172153734 ns\n\
        drm-engine-compute:\t8940861 ns\n";

    #[test]
    fn fdinfo_parsing() {
        let c = parse_fdinfo(AMD).unwrap();
        assert_eq!((c.pdev.as_str(), c.id), ("0000:05:00.0", 51));
        assert_eq!((c.vram_bytes, c.gtt_bytes), (101_508 * 1024, 88_632 * 1024));
        assert_eq!(c.engines, vec![("gfx".to_string(), 172_153_734), ("compute".to_string(), 8_940_861)]);
        // Older kernels only have drm-memory-*; i915 reports engine capacity, which is not a time.
        let old = "drm-client-id:\t3\ndrm-pdev:\t0000:00:02.0\ndrm-memory-vram:\t2 MiB\ndrm-engine-render:\t10 ns\n\
            drm-engine-capacity-video:\t2\n";
        let c = parse_fdinfo(old).unwrap();
        assert_eq!(c.vram_bytes, 2 << 20);
        assert_eq!(c.engines, vec![("render".to_string(), 10)]);
        assert_eq!(parse_fdinfo("pos:\t0\nflags:\t0100002\n"), None);
    }

    #[test]
    fn busy_is_the_busiest_engine_over_wall_time() {
        let client = |id, gfx, compute| DrmClient {
            id,
            engines: vec![("gfx".into(), gfx), ("compute".into(), compute)],
            ..DrmClient::default()
        };
        let prev: HashMap<u64, Vec<(String, u64)>> =
            [(1, vec![("gfx".to_string(), 100), ("compute".to_string(), 0)])].into_iter().collect();
        // Client 1 ran gfx for 400 ns, client 2 (new) 300 ns: 700 of 1000 ns.
        let now = [client(1, 500, 50), client(2, 300, 0)];
        assert!((drm_busy(&now, &prev, 1000) - 70.0).abs() < 0.01);
        assert_eq!(drm_busy(&now, &prev, 100), 100.0);
        assert_eq!(drm_busy(&[], &prev, 1000), 0.0);
        assert!(drm_busy(&[DrmClient { id: 3, ..DrmClient::default() }], &prev, 1000).is_nan());
    }

    pub(crate) fn test_adapter(vendor: Vendor) -> Adapter {
        Adapter {
            slot: "0000:05:00.0".into(),
            vendor,
            info: GpuInfo { name: "x".into(), adapter_id: "x".into(), dedicated_total_mb: 0, integrated: true },
        }
    }

    fn nvidia(slot: &str) -> Adapter {
        let mut a = adapter("NVIDIA GPU 10DE:2860", 0);
        (a.slot, a.vendor) = (slot.into(), Vendor::Nvidia);
        a
    }

    #[test]
    fn only_an_active_gpu_is_awake() {
        for status in ["suspended\n", "suspending", "resuming", "error"] {
            assert!(asleep_status(Some(status)), "{status}");
        }
        for status in [Some("active\n"), Some("unsupported"), None] {
            assert!(!asleep_status(status), "{status:?}");
        }
    }

    #[test]
    fn first_drm_check_measures_a_window() {
        let mut t = Tracker::new(test_adapter(Vendor::Amd));
        let client = |ns| DrmClient { id: 7, engines: vec![("gfx".into(), ns)], ..DrmClient::default() };
        // Time passes between making the tracker and the first check: it must not count.
        std::thread::sleep(Duration::from_millis(300));
        // The game's gfx counter grows 50 ms between the two scans, which are 100 ms apart.
        let mut ns = 0;
        let scan = || {
            let c = client(ns);
            ns += 50_000_000;
            HashMap::from([(42, vec![c])])
        };
        let mut paused = 0;
        let busy = t.drm_busy_by_pid(scan, |_| {
            paused += 1;
            std::thread::sleep(Duration::from_millis(100));
        });
        assert_eq!(paused, 1, "the first call waits for a measurement window");
        assert!((35.0..=50.5).contains(&busy[&42]), "50 ms of 100 ms is about 50 %: {busy:?}");
        // Later calls reuse the previous counters and do not wait.
        let busy = t.drm_busy_by_pid(|| HashMap::from([(42, vec![client(50_000_000)])]), |_| panic!("no wait"));
        assert_eq!(busy[&42], 0.0);
    }

    #[test]
    fn sleeping_nvidia_gpu_is_unmeasured_until_it_wakes() {
        let mut t = Tracker::new(nvidia("0000:01:00.0"));
        let never = |_: u64| -> (Usage, Option<u64>) { panic!("NVML must not be called while the GPU sleeps") };
        // Asleep since the job started: not measured, and NVML is left alone.
        let u = t.nvidia_step(true, never);
        assert!(u.asleep && u.busy_percent.is_nan() && u.vram_mb == Some(0), "{u:?}");
        let slept_at = t.nvml_since_us;
        assert!(t.nvidia_step(true, never).asleep);
        assert!(t.nvml_since_us >= slept_at);
        // The job wakes it: NVML is asked only for samples since the last check while it slept.
        let since = t.nvml_since_us;
        let u = t.nvidia_step(false, |from| {
            assert_eq!(from, since);
            (Usage::measured(1500, 80.0), Some(from + 10))
        });
        assert_eq!(u, Usage::measured(1500, 80.0));
        assert_eq!(t.nvml_since_us, since + 10);
        // Asleep right after a measurement: nothing can use it, a measured 0 %.
        assert_eq!(t.nvidia_step(true, never), Usage::measured(0, 0.0));
        assert_eq!(t.nvidia_step(true, never), Usage::measured(0, 0.0));
    }

    #[test]
    fn a_gpu_awake_without_a_value_is_not_closed_as_zero() {
        let never = |_: u64| -> (Usage, Option<u64>) { panic!("NVML must not be called while the GPU sleeps") };
        let no_value = |_: u64| (Usage::measured(0, f32::NAN), None);
        // Awake, but NVML gave nothing (init failed, no utilisation samples), then asleep.
        let mut t = Tracker::new(nvidia("0000:01:00.0"));
        let since = t.nvml_since_us;
        assert!(t.nvidia_step(false, no_value).busy_percent.is_nan());
        assert_eq!(t.nvml_since_us, since, "a failed query keeps the window open");
        assert!(t.nvidia_step(true, never).asleep);
        // Measured, then no value, then asleep: still not a 0 % over the unknown time.
        let mut t = Tracker::new(nvidia("0000:01:00.0"));
        assert_eq!(t.nvidia_step(false, |f| (Usage::measured(10, 40.0), Some(f))).busy_percent, 40.0);
        assert!(t.nvidia_step(false, no_value).busy_percent.is_nan());
        assert!(t.nvidia_step(true, never).asleep);
        // The next measurement counts again.
        assert_eq!(t.nvidia_step(false, |f| (Usage::measured(10, 5.0), Some(f))).busy_percent, 5.0);
        assert_eq!(t.nvidia_step(true, never), Usage::measured(0, 0.0));
    }

    #[test]
    fn unread_nvidia_memory_stays_unread_and_a_sleeping_gpu_holds_none() {
        let never = |_: u64| -> (Usage, Option<u64>) { panic!("NVML must not be called while the GPU sleeps") };
        let mut t = Tracker::new(nvidia("0000:01:00.0"));
        // Asleep before the first measurement: busy not measured, VRAM 0.
        assert_eq!(t.nvidia_step(true, never).vram_mb, Some(0));
        // Awake, utilisation read but no process lists: VRAM unknown, not 0.
        let unread = Usage { vram_mb: None, busy_percent: 30.0, asleep: false };
        assert_eq!(t.nvidia_step(false, |f| (unread, Some(f))), unread);
        // Asleep after that measurement: a measured 0, VRAM included.
        assert_eq!(t.nvidia_step(true, never), Usage::measured(0, 0.0));
    }

    #[test]
    fn measure_reads_the_power_state_of_the_tracked_gpu() {
        let root = std::env::temp_dir().join(format!("rigsem-pci-{}", std::process::id()));
        let slot = "0000:7f:00.0";
        let power = root.join(slot).join("power");
        std::fs::create_dir_all(&power).unwrap();
        let mut t = Tracker::for_test(nvidia(slot), &root);
        // Only sleeping states: an awake GPU here would reach the real NVML.
        for status in ["suspended\n", "suspending\n", "resuming\n", "error\n"] {
            std::fs::write(power.join("runtime_status"), status).unwrap();
            assert!(t.gpu_asleep(), "{status}");
            let u = t.measure(&HashSet::from([std::process::id()]));
            assert!(u.asleep && u.busy_percent.is_nan() && u.vram_mb == Some(0), "{status}: {u:?}");
            assert_eq!(t.busy_by_pid(), Some(HashMap::new()), "{status}");
        }
        std::fs::write(power.join("runtime_status"), "active\n").unwrap();
        assert!(!t.gpu_asleep());
        std::fs::remove_file(power.join("runtime_status")).unwrap();
        assert!(!t.gpu_asleep(), "no runtime power management: awake");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn sizes() {
        assert_eq!(size_bytes("12 KiB"), Some(12 << 10));
        assert_eq!(size_bytes("0"), Some(0));
        assert_eq!(size_bytes("3 GiB"), Some(3 << 30));
        assert_eq!(size_bytes("x"), None);
        assert_eq!(size_bytes("1 parsec"), None);
    }

    #[test]
    fn ioctl_number_matches_the_header() {
        assert_eq!(size_of::<AmdgpuInfo>(), 32);
        assert_eq!(DRM_IOCTL_AMDGPU_INFO, 0x4020_6445);
    }

    fn adapter(name: &str, mb: u64) -> Adapter {
        Adapter {
            info: GpuInfo {
                name: name.into(),
                adapter_id: format!("pci-{name}"),
                dedicated_total_mb: mb,
                integrated: mb < 512,
            },
            slot: name.into(),
            vendor: Vendor::Amd,
        }
    }

    #[test]
    fn selection_by_name_then_memory() {
        let list = vec![adapter("AMD GPU 1002:15BF", 512), adapter("NVIDIA GeForce RTX 4070 Laptop GPU", 8188)];
        assert_eq!(select(list.clone(), None).unwrap().info.dedicated_total_mb, 8188);
        assert_eq!(select(list.clone(), Some(" amd ")).unwrap().info.dedicated_total_mb, 512);
        assert_eq!(select(list.clone(), Some("matrox")).unwrap().info.dedicated_total_mb, 8188);
        assert_eq!(select(Vec::new(), None), None);
        // A discrete GPU whose memory is unknown (a sleeping NVIDIA GPU) still beats an integrated one.
        let mut asleep = adapter("NVIDIA GPU 10DE:2860", 0);
        (asleep.vendor, asleep.info.integrated) = (Vendor::Nvidia, false);
        let list = vec![adapter("AMD GPU 1002:15BF", 256), asleep];
        assert_eq!(select(list, None).unwrap().vendor, Vendor::Nvidia);
    }

    #[test]
    fn amdgpu_ids_lookup() {
        let ids = "# List of AMDGPU IDs\n1.0.0\n15BF,\tC1,\tAMD Radeon 780M\n15BF,\tC2,\tAMD Radeon 760M\n\
            744C,\tC8,\tAMD Radeon RX 7900 XTX\n";
        assert_eq!(amdgpu_ids_name(ids, "15BF", "c1").as_deref(), Some("AMD Radeon 780M"));
        assert_eq!(amdgpu_ids_name(ids, "15bf", "C2").as_deref(), Some("AMD Radeon 760M"));
        assert_eq!(amdgpu_ids_name(ids, "744C", "c8").as_deref(), Some("AMD Radeon RX 7900 XTX"));
        assert_eq!(amdgpu_ids_name(ids, "15BF", "c9"), None);
        assert_eq!(amdgpu_ids_name(ids, "x", "c1"), None);
    }

    /// The real adapters of this machine, whatever they are, are consistent.
    #[test]
    fn listed_adapters_are_sane() {
        for a in adapters() {
            assert!(a.info.adapter_id == adapter_id(&a.slot), "{a:?}");
            // A sleeping NVIDIA GPU is listed from sysfs, without its memory size.
            let asleep = a.vendor == Vendor::Nvidia && a.info.name.starts_with("NVIDIA GPU 10DE:");
            assert!(a.vendor == Vendor::Intel || asleep || a.info.dedicated_total_mb > 0, "{a:?}");
            assert!(!a.info.integrated || a.vendor != Vendor::Nvidia, "{a:?}");
        }
    }
}
