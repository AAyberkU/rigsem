//! NVIDIA Management Library (NVML), loaded at run time from `libnvidia-ml.so.1`, which the
//! proprietary driver installs. No build-time dependency: without the library every call returns
//! None and rigsem runs without NVIDIA numbers (fail open).
//!
//! NVML keeps the GPU's device files open between `nvmlInit` and `nvmlShutdown`, which can keep
//! a laptop's discrete GPU awake. So when a GPU uses runtime power management
//! (`power/control` is `auto`), every use is one short session (about 15 ms) and the library
//! handle is the only thing kept. When no NVIDIA GPU can suspend, one session stays open for the
//! life of the process instead, so queue polls and GPU samples do not pay for `nvmlInit` again.

use std::collections::HashMap;
use std::ffi::{CStr, c_char, c_int, c_uint, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};

type Ret = c_int;
type Device = *mut c_void;

const SUCCESS: Ret = 0;
const ERROR_NOT_FOUND: Ret = 6;
const ERROR_INSUFFICIENT_SIZE: Ret = 7;
/// `NVML_VALUE_NOT_AVAILABLE` in `usedGpuMemory`.
const NOT_AVAILABLE: u64 = u64::MAX;

#[repr(C)]
#[derive(Default)]
struct Memory {
    total: u64,
    free: u64,
    used: u64,
}

#[repr(C)]
struct PciInfo {
    bus_id_legacy: [c_char; 16],
    domain: c_uint,
    bus: c_uint,
    device: c_uint,
    pci_device_id: c_uint,
    pci_sub_system_id: c_uint,
    bus_id: [c_char; 32],
}

/// `nvmlProcessInfo_t` (`nvmlProcessInfo_v2_t`) as the `_v3` and `_v2` process queries fill it.
/// Every nvml.h that declares `_v2` (API 11, drivers from R450 on, the R470 legacy branch
/// included) gives it these four fields; `_v3` (R510 on) takes the same struct. Only the
/// unversioned query uses the shorter `nvmlProcessInfo_v1_t` (pid and memory), and rigsem does not
/// call it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessInfo {
    pid: c_uint,
    used_gpu_memory: u64,
    gpu_instance_id: c_uint,
    compute_instance_id: c_uint,
}

/// `nvmlProcessUtilizationSample_t`.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct UtilSample {
    pid: c_uint,
    time_stamp: u64,
    sm_util: c_uint,
    mem_util: c_uint,
    enc_util: c_uint,
    dec_util: c_uint,
}

type InitFn = unsafe extern "C" fn() -> Ret;
type CountFn = unsafe extern "C" fn(*mut c_uint) -> Ret;
type ByIndexFn = unsafe extern "C" fn(c_uint, *mut Device) -> Ret;
type NameFn = unsafe extern "C" fn(Device, *mut c_char, c_uint) -> Ret;
type MemoryFn = unsafe extern "C" fn(Device, *mut Memory) -> Ret;
type PciFn = unsafe extern "C" fn(Device, *mut PciInfo) -> Ret;
type VersionFn = unsafe extern "C" fn(*mut c_char, c_uint) -> Ret;
type ProcsFn = unsafe extern "C" fn(Device, *mut c_uint, *mut ProcessInfo) -> Ret;
type UtilFn = unsafe extern "C" fn(Device, *mut UtilSample, *mut c_uint, u64) -> Ret;

struct Api {
    init: InitFn,
    shutdown: InitFn,
    count: CountFn,
    by_index: ByIndexFn,
    name: NameFn,
    memory: MemoryFn,
    pci: PciFn,
    driver_version: Option<VersionFn>,
    compute_procs: Option<ProcsFn>,
    graphics_procs: Option<ProcsFn>,
    process_util: Option<UtilFn>,
}

/// The library, loaded once per process. None when it is not installed.
fn api() -> Option<&'static Api> {
    static API: OnceLock<Option<Api>> = OnceLock::new();
    API.get_or_init(load).as_ref()
}

fn load() -> Option<Api> {
    // SAFETY: dlopen with a constant, NUL-terminated name. The handle is never closed, so the
    // function pointers below stay valid for the life of the process.
    let lib = unsafe { libc::dlopen(c"libnvidia-ml.so.1".as_ptr(), libc::RTLD_NOW | libc::RTLD_LOCAL) };
    if lib.is_null() {
        return None;
    }
    let sym = |name: &CStr| {
        // SAFETY: `lib` is a valid handle and `name` is NUL-terminated.
        let p = unsafe { libc::dlsym(lib, name.as_ptr()) };
        (!p.is_null()).then_some(p)
    };
    // SAFETY (every `as_fn`): each symbol is the NVML function of that name, whose C signature
    // the target type spells out (nvml.h, API version 12).
    unsafe {
        Some(Api {
            init: as_fn::<InitFn>(sym(c"nvmlInit_v2")?),
            shutdown: as_fn::<InitFn>(sym(c"nvmlShutdown")?),
            count: as_fn::<CountFn>(sym(c"nvmlDeviceGetCount_v2")?),
            by_index: as_fn::<ByIndexFn>(sym(c"nvmlDeviceGetHandleByIndex_v2")?),
            name: as_fn::<NameFn>(sym(c"nvmlDeviceGetName")?),
            memory: as_fn::<MemoryFn>(sym(c"nvmlDeviceGetMemoryInfo")?),
            pci: as_fn::<PciFn>(sym(c"nvmlDeviceGetPciInfo_v3")?),
            driver_version: sym(c"nvmlSystemGetDriverVersion").map(|p| as_fn::<VersionFn>(p)),
            // Drivers before R510 (the 470 legacy branch) have no `_v3`; their `_v2` fills the same struct.
            compute_procs: sym(c"nvmlDeviceGetComputeRunningProcesses_v3")
                .or_else(|| sym(c"nvmlDeviceGetComputeRunningProcesses_v2"))
                .map(|p| as_fn::<ProcsFn>(p)),
            graphics_procs: sym(c"nvmlDeviceGetGraphicsRunningProcesses_v3")
                .or_else(|| sym(c"nvmlDeviceGetGraphicsRunningProcesses_v2"))
                .map(|p| as_fn::<ProcsFn>(p)),
            process_util: sym(c"nvmlDeviceGetProcessUtilization").map(|p| as_fn::<UtilFn>(p)),
        })
    }
}

/// A symbol address as a function pointer of type `F`.
///
/// # Safety
/// `p` must be the address of a function with exactly the signature `F`, and `F` must be a
/// function pointer type.
unsafe fn as_fn<F: Copy>(p: *mut c_void) -> F {
    debug_assert_eq!(size_of::<F>(), size_of::<*mut c_void>());
    // SAFETY: the caller guarantees `F` is a function pointer type for this address.
    unsafe { std::mem::transmute_copy::<*mut c_void, F>(&p) }
}

/// Is the library installed?
pub(super) fn available() -> bool {
    api().is_some()
}

/// One NVIDIA GPU.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct DeviceInfo {
    pub name: String,
    /// PCI slot as sysfs writes it, e.g. `0000:01:00.0`.
    pub slot: String,
    pub total_bytes: u64,
    pub used_bytes: u64,
}

/// Per-process utilisation of one GPU, percent per engine (mean of the samples NVML returned).
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub(super) struct ProcessUtil {
    pub sm: f32,
    pub enc: f32,
    pub dec: f32,
}

impl ProcessUtil {
    pub fn busiest(&self) -> f32 {
        self.sm.max(self.enc).max(self.dec)
    }
}

/// An initialised NVML. Dropping a short session shuts NVML down again; the kept one stays open.
pub(super) struct Session {
    api: &'static Api,
    /// This value made its own `nvmlInit` (a short session) and shuts NVML down when dropped.
    owned: bool,
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.owned {
            // SAFETY: paired with the successful nvmlInit in `session`.
            unsafe { (self.api.shutdown)() };
        }
    }
}

/// Start NVML. When no NVIDIA GPU uses runtime power management, the first successful init is
/// kept for the rest of the process and every later call reuses it. Otherwise this is a short
/// session for the length of one query, so a laptop dGPU can suspend between queries. None when
/// the library is missing or init fails (no NVIDIA driver loaded).
pub(super) fn session() -> Option<Session> {
    static KEPT: AtomicBool = AtomicBool::new(false);
    let api = api()?;
    let keep = keep_open();
    if keep && KEPT.load(Ordering::Acquire) {
        return Some(Session { api, owned: false });
    }
    // SAFETY: plain call without arguments.
    if unsafe { (api.init)() } != SUCCESS {
        return None;
    }
    if keep {
        // Never shut down; the process exit closes it. A racing second init only raises NVML's
        // reference count.
        KEPT.store(true, Ordering::Release);
    }
    Some(Session { api, owned: !keep })
}

/// May an NVML session stay open? Only when every NVIDIA GPU has runtime power management off,
/// so an open session cannot keep a GPU from suspending. Decided once per process.
fn keep_open() -> bool {
    static KEEP: OnceLock<bool> = OnceLock::new();
    *KEEP.get_or_init(super::gpu::nvidia_always_on)
}

/// NVML's `busId` (`00000000:01:00.0`, 8-hex domain) or `busIdLegacy` in the form sysfs uses:
/// lowercase, the domain with at least 4 hex digits (`0000:01:00.0`, `10000:e1:00.0`).
fn sysfs_slot(bus_id: &str) -> Option<String> {
    let (domain, rest) = bus_id.trim().split_once(':')?;
    let domain = u32::from_str_radix(domain, 16).ok()?;
    Some(format!("{domain:04x}:{}", rest.to_lowercase()))
}

fn text(buf: &[c_char]) -> String {
    // `c_char` is `i8` on x86_64 and `u8` on aarch64; `to_ne_bytes` gives the byte on both
    // (`c as u8` is an unnecessary cast there, which clippy rejects).
    let bytes: Vec<u8> = buf.iter().take_while(|&&c| c != 0).map(|&c| c.to_ne_bytes()[0]).collect();
    String::from_utf8_lossy(&bytes).into_owned()
}

impl Session {
    pub fn driver_version(&self) -> Option<String> {
        let f = self.api.driver_version?;
        let mut buf = [0 as c_char; 96];
        // SAFETY: `buf` has the length passed.
        (unsafe { f(buf.as_mut_ptr(), buf.len() as c_uint) } == SUCCESS).then(|| text(&buf))
    }

    fn handles(&self) -> Vec<Device> {
        let mut count: c_uint = 0;
        // SAFETY: `count` is a valid out-pointer.
        if unsafe { (self.api.count)(&mut count) } != SUCCESS {
            return Vec::new();
        }
        (0..count)
            .filter_map(|i| {
                let mut dev: Device = std::ptr::null_mut();
                // SAFETY: `dev` is a valid out-pointer.
                (unsafe { (self.api.by_index)(i, &mut dev) } == SUCCESS).then_some(dev)
            })
            .collect()
    }

    fn info(&self, dev: Device) -> Option<DeviceInfo> {
        let mut name = [0 as c_char; 96];
        // SAFETY: `name` has the length passed; `dev` came from NVML in this session.
        if unsafe { (self.api.name)(dev, name.as_mut_ptr(), name.len() as c_uint) } != SUCCESS {
            return None;
        }
        // SAFETY: an all-zero PciInfo is valid; NVML fills it.
        let mut pci: PciInfo = unsafe { std::mem::zeroed() };
        // SAFETY: `pci` is a valid out-pointer.
        if unsafe { (self.api.pci)(dev, &mut pci) } != SUCCESS {
            return None;
        }
        let mut mem = Memory::default();
        // SAFETY: `mem` is a valid out-pointer.
        if unsafe { (self.api.memory)(dev, &mut mem) } != SUCCESS {
            return None;
        }
        Some(DeviceInfo {
            name: text(&name),
            slot: sysfs_slot(&text(&pci.bus_id))
                .or_else(|| sysfs_slot(&text(&pci.bus_id_legacy)))
                .unwrap_or_else(|| text(&pci.bus_id_legacy).to_lowercase()),
            total_bytes: mem.total,
            used_bytes: mem.used,
        })
    }

    /// Every NVIDIA GPU NVML sees.
    pub fn devices(&self) -> Vec<DeviceInfo> {
        self.handles().into_iter().filter_map(|d| self.info(d)).collect()
    }

    fn device(&self, slot: &str) -> Option<(Device, DeviceInfo)> {
        self.handles().into_iter().find_map(|d| self.info(d).filter(|i| i.slot == slot).map(|i| (d, i)))
    }

    /// The GPU in PCI slot `slot`.
    pub fn device_info(&self, slot: &str) -> Option<DeviceInfo> {
        self.device(slot).map(|(_, i)| i)
    }

    /// GPU memory per PID on the GPU in `slot`, bytes. A process that shows up as both a compute
    /// and a graphics client is counted once. None when NVML cannot list processes (neither list
    /// function exists, or both fail): the memory is then unknown, not 0.
    pub fn process_memory(&self, slot: &str) -> Option<HashMap<u32, u64>> {
        let (dev, _) = self.device(slot)?;
        let lists = [self.api.compute_procs, self.api.graphics_procs];
        if lists.iter().all(Option::is_none) {
            return None;
        }
        let mut by_pid: HashMap<u32, u64> = HashMap::new();
        let mut any_ok = false;
        for f in lists.into_iter().flatten() {
            let Some(procs) = list_processes(f, dev) else { continue };
            any_ok = true;
            for p in procs {
                let bytes = if p.used_gpu_memory == NOT_AVAILABLE { 0 } else { p.used_gpu_memory };
                let slot = by_pid.entry(p.pid).or_insert(0);
                *slot = (*slot).max(bytes);
            }
        }
        any_ok.then_some(by_pid)
    }

    /// Utilisation per PID on the GPU in `slot` from samples newer than `since_us` (microseconds
    /// since the Unix epoch), and the newest sample time. Outer None: not supported. An empty map:
    /// no process used the GPU since then.
    pub fn process_util(&self, slot: &str, since_us: u64) -> Option<(HashMap<u32, ProcessUtil>, u64)> {
        let f = self.api.process_util?;
        let (dev, _) = self.device(slot)?;
        let mut count: c_uint = 0;
        // SAFETY: a null buffer asks for the number of samples.
        let rc = unsafe { f(dev, std::ptr::null_mut(), &mut count, since_us) };
        match rc {
            ERROR_NOT_FOUND => return Some((HashMap::new(), since_us)),
            SUCCESS | ERROR_INSUFFICIENT_SIZE => {}
            _ => return None,
        }
        let mut buf = vec![UtilSample::default(); count as usize + 8];
        let mut count = buf.len() as c_uint;
        // SAFETY: `buf` holds `count` samples.
        let rc = unsafe { f(dev, buf.as_mut_ptr(), &mut count, since_us) };
        match rc {
            ERROR_NOT_FOUND => return Some((HashMap::new(), since_us)),
            SUCCESS => {}
            _ => return None,
        }
        buf.truncate(count as usize);
        let newest = buf.iter().map(|s| s.time_stamp).max().unwrap_or(since_us).max(since_us);
        Some((mean_by_pid(&buf), newest))
    }
}

/// Call one of the `_v3` (or `_v2`) process list functions, growing the buffer when NVML asks for more.
fn list_processes(f: ProcsFn, dev: Device) -> Option<Vec<ProcessInfo>> {
    let mut size = 64usize;
    for _ in 0..4 {
        let mut buf = vec![ProcessInfo::default(); size];
        let mut count = size as c_uint;
        // SAFETY: `buf` holds `count` entries.
        match unsafe { f(dev, &mut count, buf.as_mut_ptr()) } {
            SUCCESS => {
                buf.truncate(count as usize);
                return Some(buf);
            }
            ERROR_INSUFFICIENT_SIZE => size = count as usize + 16,
            _ => return None,
        }
    }
    None
}

/// Mean utilisation per PID over its samples (NVML may return several per process).
fn mean_by_pid(samples: &[UtilSample]) -> HashMap<u32, ProcessUtil> {
    let mut sums: HashMap<u32, (ProcessUtil, u32)> = HashMap::new();
    for s in samples.iter().filter(|s| s.pid != 0) {
        let e = sums.entry(s.pid).or_default();
        e.0.sm += s.sm_util as f32;
        e.0.enc += s.enc_util as f32;
        e.0.dec += s.dec_util as f32;
        e.1 += 1;
    }
    sums.into_iter()
        .map(|(pid, (u, n))| {
            let n = n as f32;
            (pid, ProcessUtil { sm: u.sm / n, enc: u.enc / n, dec: u.dec / n })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_average_per_process() {
        let s = |pid, sm, enc| UtilSample { pid, sm_util: sm, enc_util: enc, ..UtilSample::default() };
        let m = mean_by_pid(&[s(7, 80, 0), s(7, 40, 10), s(9, 5, 0), s(0, 100, 100)]);
        assert_eq!(m.len(), 2);
        assert_eq!(m[&7], ProcessUtil { sm: 60.0, enc: 5.0, dec: 0.0 });
        assert_eq!(m[&9].busiest(), 5.0);
    }

    #[test]
    fn bus_ids_become_sysfs_slots() {
        assert_eq!(sysfs_slot("00000000:01:00.0").as_deref(), Some("0000:01:00.0"));
        assert_eq!(sysfs_slot("0000:0A:00.0").as_deref(), Some("0000:0a:00.0"));
        assert_eq!(sysfs_slot("00010000:E1:00.0").as_deref(), Some("10000:e1:00.0"));
        assert_eq!(sysfs_slot(""), None);
        assert_eq!(sysfs_slot("zz:01:00.0"), None);
    }

    #[test]
    fn c_strings_stop_at_nul_and_keep_high_bytes() {
        // "Gö" in UTF-8 is 47 C3 B6: bytes above 0x7f are negative where c_char is i8.
        let buf: Vec<c_char> = [0x47u8, 0xC3, 0xB6, 0, 0x41].iter().map(|&b| c_char::from_ne_bytes([b])).collect();
        assert_eq!(text(&buf), "Gö");
        assert_eq!(text(&[]), "");
    }

    #[test]
    fn struct_layouts_match_nvml_h() {
        // nvmlProcessInfo_v2_t: pid, usedGpuMemory, gpuInstanceId, computeInstanceId (also `_v3`'s).
        assert_eq!(size_of::<ProcessInfo>(), 24);
        assert_eq!(std::mem::offset_of!(ProcessInfo, used_gpu_memory), 8);
        assert_eq!(std::mem::offset_of!(ProcessInfo, compute_instance_id), 20);
        assert_eq!(size_of::<UtilSample>(), 32);
        assert_eq!(size_of::<PciInfo>(), 68);
        assert_eq!(size_of::<Memory>(), 24);
    }

    /// Only meaningful on a machine with the NVIDIA driver; elsewhere NVML is simply absent.
    /// Skipped while any NVIDIA GPU sleeps: `nvmlInit` would wake it, which rigsem itself never
    /// does, and a test run should not either.
    #[test]
    fn devices_are_listed_when_nvml_works() {
        use super::super::gpu;
        if gpu::nvidia_pci_slots().iter().any(|s| gpu::asleep(s)) {
            return;
        }
        let Some(s) = session() else { return };
        for d in s.devices() {
            assert!(!d.name.is_empty() && d.total_bytes > 0, "{d:?}");
            assert_eq!(d.slot.len(), 12, "{d:?}");
            assert_eq!(s.device_info(&d.slot).map(|i| i.name), Some(d.name.clone()));
            assert!(s.process_memory(&d.slot).is_some());
        }
    }
}
