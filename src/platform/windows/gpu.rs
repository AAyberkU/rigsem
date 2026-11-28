//! GPU adapters (DXGI) and the PDH GPU counters, which are vendor-neutral under WDDM.
//!
//! PDH instance names carry the process and the adapter LUID:
//! - `\GPU Adapter Memory`: `luid_0x00000000_0x0000a543_phys_0`
//! - `\GPU Process Memory`: `pid_39664_luid_0x00000000_0x0000a543_phys_0`
//! - `\GPU Engine`: `pid_39664_luid_0x00000000_0x0000A543_phys_0_eng_0_engtype_3D`

use super::mib;
use super::pdh::{Counter, Query, Sample};
use super::process::wide_to_string;
use crate::types::GpuInfo;
use anyhow::{Context, Result};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_ERROR_NOT_FOUND, IDXGIFactory1,
};

/// Adapters reporting less dedicated memory than this are integrated (iGPU/APU carve-out).
const INTEGRATED_BELOW_MB: u64 = 512;

pub(super) const ADAPTER_DEDICATED: &str = r"\GPU Adapter Memory(*)\Dedicated Usage";
pub(super) const PROCESS_DEDICATED: &str = r"\GPU Process Memory(*)\Dedicated Usage";
const PROCESS_SHARED: &str = r"\GPU Process Memory(*)\Shared Usage";
const ENGINE_UTILIZATION: &str = r"\GPU Engine(*)\Utilization Percentage";

/// Every hardware adapter DXGI reports, in DXGI order (software renderers skipped).
pub fn list_gpus() -> Result<Vec<GpuInfo>> {
    // SAFETY: plain factory creation; DXGI needs no COM apartment.
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.context("CreateDXGIFactory1")?;
    let mut out = Vec::new();
    for index in 0.. {
        // SAFETY: valid factory; an index past the end returns DXGI_ERROR_NOT_FOUND.
        let adapter = match unsafe { factory.EnumAdapters1(index) } {
            Ok(adapter) => adapter,
            Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
            Err(e) => return Err(e).context("IDXGIFactory1::EnumAdapters1"),
        };
        // SAFETY: valid adapter interface.
        let desc = unsafe { adapter.GetDesc1() }.context("IDXGIAdapter1::GetDesc1")?;
        if !is_software(&desc) {
            out.push(info_from(&desc));
        }
    }
    Ok(out)
}

fn is_software(desc: &DXGI_ADAPTER_DESC1) -> bool {
    desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32 != 0
        || wide_to_string(&desc.Description).contains("Microsoft Basic Render Driver")
}

fn info_from(desc: &DXGI_ADAPTER_DESC1) -> GpuInfo {
    let dedicated_total_mb = mib(desc.DedicatedVideoMemory as u64);
    GpuInfo {
        name: wide_to_string(&desc.Description).trim().to_string(),
        adapter_id: adapter_id(desc.AdapterLuid.HighPart as u32, desc.AdapterLuid.LowPart),
        dedicated_total_mb,
        integrated: dedicated_total_mb < INTEGRATED_BELOW_MB,
    }
}

/// The LUID as PDH writes it in instance names.
fn adapter_id(high: u32, low: u32) -> String {
    format!("luid_0x{high:08x}_0x{low:08x}")
}

/// The adapter whose name contains `wanted` (case-insensitive), else the one with the most
/// dedicated memory.
pub(super) fn select(adapters: Vec<GpuInfo>, wanted: Option<&str>) -> Option<GpuInfo> {
    let wanted = wanted.map(str::trim).filter(|w| !w.is_empty()).map(str::to_lowercase);
    if let Some(w) = &wanted
        && let Some(hit) = adapters.iter().find(|a| a.name.to_lowercase().contains(w.as_str()))
    {
        return Some(hit.clone());
    }
    adapters.into_iter().max_by_key(|a| a.dedicated_total_mb)
}

// The adapter chosen by the first `Probe` of this process, so a later `Job` samples the same
// adapter. `Job::spawn` gets no config, so without a Probe it falls back to the default choice.
static SELECTED_ADAPTER: OnceLock<Option<String>> = OnceLock::new();

pub(super) fn remember_selected(adapter_id: Option<&str>) {
    let _ = SELECTED_ADAPTER.set(adapter_id.map(str::to_string));
}

pub(super) fn selected_adapter_id() -> Option<String> {
    SELECTED_ADAPTER.get_or_init(|| list_gpus().ok().and_then(|a| select(a, None)).map(|g| g.adapter_id)).clone()
}

/// `pid_<pid>_<rest>` → (pid, rest).
fn split_pid(instance: &str) -> Option<(u32, &str)> {
    let (pid, rest) = instance.strip_prefix("pid_")?.split_once('_')?;
    Some((pid.parse().ok()?, rest))
}

/// Instance text (after the pid) belongs to `adapter`; every adapter when None.
fn on_adapter(rest: &str, adapter: Option<&str>) -> bool {
    adapter.is_none_or(|a| rest.get(..a.len()).is_some_and(|p| p.eq_ignore_ascii_case(a)))
}

/// Dedicated usage of one adapter in bytes: the exact `<adapter>_phys_0` instance, else the sum
/// of every instance that starts with the adapter id.
pub(super) fn adapter_bytes(samples: &[Sample], adapter: &str) -> f64 {
    let exact = format!("{adapter}_phys_0");
    if let Some(s) = samples.iter().find(|s| s.name.eq_ignore_ascii_case(&exact)) {
        return s.value;
    }
    samples.iter().filter(|s| on_adapter(&s.name, Some(adapter))).map(|s| s.value).sum()
}

/// Sum of a per-process memory counter over `pids`.
fn sum_for(samples: &[Sample], pids: &HashSet<u32>, adapter: Option<&str>) -> f64 {
    samples
        .iter()
        .filter(|s| split_pid(&s.name).is_some_and(|(pid, rest)| pids.contains(&pid) && on_adapter(rest, adapter)))
        .map(|s| s.value)
        .sum()
}

/// Per engine, sum the utilisation of `pids`; return the busiest engine (Task Manager's view).
fn busiest_engine(samples: &[Sample], pids: &HashSet<u32>, adapter: Option<&str>) -> f64 {
    let mut per_engine: HashMap<&str, f64> = HashMap::new();
    for s in samples {
        if let Some((pid, engine)) = split_pid(&s.name)
            && pids.contains(&pid)
            && on_adapter(engine, adapter)
        {
            *per_engine.entry(engine).or_default() += s.value;
        }
    }
    per_engine.into_values().fold(0.0, f64::max)
}

/// Highest 3D-engine utilisation per process on `adapter`.
fn three_d_per_process(samples: &[Sample], adapter: Option<&str>) -> HashMap<u32, f64> {
    let mut out: HashMap<u32, f64> = HashMap::new();
    for s in samples {
        if let Some((pid, engine)) = split_pid(&s.name)
            && on_adapter(engine, adapter)
            && engine.to_ascii_lowercase().ends_with("engtype_3d")
        {
            let v = out.entry(pid).or_default();
            *v = v.max(s.value);
        }
    }
    out
}

/// GPU use of a set of processes.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(super) struct ProcessGpuUsage {
    pub dedicated_mb: u64,
    pub shared_mb: u64,
    pub util_percent: f32,
}

/// Per-process GPU memory and engine counters, kept open between samples.
pub(super) struct ProcessGpuCounters {
    query: Query,
    dedicated: Counter,
    shared: Counter,
    engine: Counter,
}

impl ProcessGpuCounters {
    pub fn open() -> Result<Self> {
        let query = Query::open()?;
        let dedicated = query.add(PROCESS_DEDICATED)?;
        let shared = query.add(PROCESS_SHARED)?;
        let engine = query.add(ENGINE_UTILIZATION)?;
        Ok(Self { query, dedicated, shared, engine })
    }

    /// Collect once and sum over `pids`. Utilisation reads 0 until the second call.
    pub fn measure(&self, pids: &HashSet<u32>, adapter: Option<&str>) -> Result<ProcessGpuUsage> {
        self.query.collect()?;
        let dedicated = sum_for(&self.query.read(&self.dedicated)?, pids, adapter);
        let shared = sum_for(&self.query.read(&self.shared)?, pids, adapter);
        let util = busiest_engine(&self.query.read(&self.engine)?, pids, adapter);
        Ok(ProcessGpuUsage {
            dedicated_mb: super::mib_f64(dedicated),
            shared_mb: super::mib_f64(shared),
            util_percent: util.clamp(0.0, 100.0) as f32,
        })
    }
}

/// The engine utilisation counter alone, for game detection.
pub(super) struct EngineCounters {
    query: Query,
    engine: Counter,
    collections: u32,
}

impl EngineCounters {
    pub fn open() -> Result<Self> {
        let query = Query::open()?;
        let engine = query.add(ENGINE_UTILIZATION)?;
        Ok(Self { query, engine, collections: 0 })
    }

    /// Highest 3D-engine utilisation per process on `adapter`; None on the first call, because
    /// a rate counter needs two collections.
    pub fn three_d_by_process(&mut self, adapter: Option<&str>) -> Result<Option<HashMap<u32, f64>>> {
        self.query.collect()?;
        self.collections = self.collections.saturating_add(1);
        if self.collections < 2 {
            return Ok(None);
        }
        Ok(Some(three_d_per_process(&self.query.read(&self.engine)?, adapter)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(name: &str, value: f64) -> Sample {
        Sample { name: name.into(), value }
    }

    const NV: &str = "luid_0x00000000_0x0000a543";

    #[test]
    fn instance_parsing() {
        assert_eq!(
            split_pid("pid_39664_luid_0x00000000_0x0000a543_phys_0"),
            Some((39664, "luid_0x00000000_0x0000a543_phys_0"))
        );
        assert_eq!(split_pid("luid_0x0_phys_0"), None);
        assert_eq!(split_pid("pid_x_luid"), None);
        assert!(on_adapter("luid_0x00000000_0x0000A543_phys_0_eng_0_engtype_3D", Some(NV)));
        assert!(!on_adapter("luid_0x00000000_0x0000e94a_phys_0", Some(NV)));
        assert!(on_adapter("anything", None));
        assert_eq!(adapter_id(0, 0xa543), NV);
    }

    #[test]
    fn sums_and_engines() {
        let pids: HashSet<u32> = [10, 11].into();
        let mem = [
            s("pid_10_luid_0x00000000_0x0000a543_phys_0", 100.0),
            s("pid_11_luid_0x00000000_0x0000a543_phys_0", 50.0),
            s("pid_11_luid_0x00000000_0x0000e94a_phys_0", 7.0),
            s("pid_12_luid_0x00000000_0x0000a543_phys_0", 1000.0),
        ];
        assert_eq!(sum_for(&mem, &pids, Some(NV)), 150.0);
        assert_eq!(sum_for(&mem, &pids, None), 157.0);

        let eng = [
            s("pid_10_luid_0x00000000_0x0000A543_phys_0_eng_0_engtype_3D", 30.0),
            s("pid_11_luid_0x00000000_0x0000A543_phys_0_eng_0_engtype_3D", 40.0),
            s("pid_11_luid_0x00000000_0x0000A543_phys_0_eng_1_engtype_Compute_0", 60.0),
            s("pid_12_luid_0x00000000_0x0000A543_phys_0_eng_0_engtype_3D", 99.0),
        ];
        assert_eq!(busiest_engine(&eng, &pids, Some(NV)), 70.0);
        let three_d = three_d_per_process(&eng, Some(NV));
        assert_eq!(three_d.get(&12), Some(&99.0));
        assert_eq!(three_d.get(&11), Some(&40.0));
    }

    #[test]
    fn adapter_memory_exact_or_prefix() {
        let mem = [s("luid_0x00000000_0x0000a543_phys_0", 5.0), s("luid_0x00000000_0x0000e94a_phys_0", 1.0)];
        assert_eq!(adapter_bytes(&mem, NV), 5.0);
        let odd = [s("luid_0x00000000_0x0000a543_phys_1", 2.0), s("luid_0x00000000_0x0000a543_phys_2", 3.0)];
        assert_eq!(adapter_bytes(&odd, NV), 5.0);
    }

    #[test]
    fn selection_by_name_then_memory() {
        let gpu = |name: &str, mb| GpuInfo {
            name: name.into(),
            adapter_id: name.into(),
            dedicated_total_mb: mb,
            integrated: mb < 512,
        };
        let all = vec![gpu("AMD Radeon(TM) Graphics", 512), gpu("NVIDIA GeForce RTX 5060 Ti", 16000)];
        assert_eq!(select(all.clone(), None).unwrap().name, "NVIDIA GeForce RTX 5060 Ti");
        assert_eq!(select(all.clone(), Some("radeon")).unwrap().name, "AMD Radeon(TM) Graphics");
        assert_eq!(select(all, Some("intel")).unwrap().name, "NVIDIA GeForce RTX 5060 Ti");
        assert_eq!(select(Vec::new(), None), None);
    }
}
