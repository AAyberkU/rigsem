//! `rigsem doctor` checks and the GPU entry. Each check reports instead of failing.

use super::probe::physical_memory_mb;
use super::process::{current_process, usage};
use super::{logical_cpus, sysctl_string, sysctl_u64};
use crate::platform::Check;
use crate::types::{GpuInfo, PowerState};
use anyhow::{Context, Result};

/// Adapter id of the one GPU macOS reports.
const ADAPTER_ID: &str = "apple-unified";

/// The Apple GPU as an integrated adapter that shares system RAM. None on Intel Macs, where the
/// GPU may be discrete and this layer cannot tell: they run without a GPU entry (VRAM requests
/// are then charged to RAM as well).
pub(super) fn apple_gpu() -> Option<GpuInfo> {
    if !cfg!(target_arch = "aarch64") {
        return None;
    }
    let chip = sysctl_string("machdep.cpu.brand_string").unwrap_or_else(|| "Apple Silicon".to_string());
    Some(GpuInfo { name: format!("{chip} GPU"), adapter_id: ADAPTER_ID.into(), dedicated_total_mb: 0, integrated: true })
}

pub fn list_gpus() -> Result<Vec<GpuInfo>> {
    Ok(apple_gpu().into_iter().collect())
}

/// Apple Silicon has one GPU, so `[vram] adapter` has nothing to choose.
pub fn doctor(_cfg: &crate::config::Config) -> Vec<Check> {
    let mut checks = vec![os_check(), cpu_check(), ram_check(), gpu_check(), process_check(), priority_check()];
    checks.push(gpu_limit_check());
    checks.push(gpu_load_check());
    checks.push(thermal_check());
    checks.push(power_source_check());
    checks.push(keep_awake_check());
    checks
}

/// The IOKit counters are optional: when unreadable, GPU load is unknown (not a failure).
fn gpu_load_check() -> Check {
    let mut detail = match super::gpu::read() {
        Some(g) => format!(
            "IOKit IOAccelerator readable: GPU busy {:.0} % (machine-wide, display only), {} in use by the GPU",
            g.busy_percent,
            gb(g.memory_mb)
        ),
        None => "IOKit GPU counters not readable; GPU memory is unknown".to_string(),
    };
    detail.push_str(&match super::gpu::gpu_time_by_pid() {
        Some(m) => format!("; per-process GPU time readable ({} processes hold GPU clients)", m.len()),
        None => "; per-process GPU time not available, a job's GPU load is unmeasured (set --gpu or rely on history)".into(),
    });
    Check { name: "gpu-load".into(), ok: true, detail }
}

/// The most unified memory the GPU may use. Informational: unknown is not a failure.
fn gpu_limit_check() -> Check {
    let detail = match super::gpu_limit::working_set_limit_mb() {
        Some(mb) => {
            let source =
                if sysctl_u64("iogpu.wired_limit_mb").unwrap_or(0) > 0 { "iogpu.wired_limit_mb" } else { "Metal default" };
            format!("GPU working set limit {} ({source}); a larger VRAM request still runs, with a warning", gb(mb))
        }
        None => "GPU working set limit unknown (no Metal device); no VRAM warning".to_string(),
    };
    Check { name: "gpu-limit".into(), ok: true, detail }
}

/// Informational: the readings that `[power]` rules use. Unreadable is not a failure; the rules
/// then never hold a job.
fn thermal_check() -> Check {
    let detail = match super::power::thermal_level() {
        Some(level) => format!(
            "thermal pressure {} ({level}); [power] defer_on_thermal holds new jobs from moderate (1), heavy (2) or trapping (3)",
            PowerState::thermal_name(level)
        ),
        None => "thermal pressure not readable; defer_on_thermal would never hold a job".to_string(),
    };
    Check { name: "thermal".into(), ok: true, detail }
}

fn power_source_check() -> Check {
    let (on_battery, percent) = super::power::battery();
    let source = match on_battery {
        Some(true) => "battery power",
        Some(false) => "AC power",
        None => "power source not readable",
    };
    let charge = percent.map_or("no internal battery".to_string(), |p| format!("battery {p} %"));
    let lpm = match super::power::low_power_mode() {
        Some(true) => "Low Power Mode on",
        Some(false) => "Low Power Mode off",
        None => "Low Power Mode not readable",
    };
    Check { name: "power".into(), ok: true, detail: format!("{source}, {charge}, {lpm}") }
}

/// Informational: can rigsem hold a power assertion (`macos.keep_awake`, on by default)? Creates
/// one and drops it.
fn keep_awake_check() -> Check {
    let detail = match super::awake::KeepAwake::acquire("doctor") {
        Ok(_) => "power assertions can be created (macos.keep_awake works)".to_string(),
        Err(e) => format!("power assertions cannot be created ({e:#}); with macos.keep_awake jobs only warn"),
    };
    Check { name: "keep-awake".into(), ok: true, detail }
}

fn check(name: &str, result: Result<String>) -> Check {
    match result {
        Ok(detail) => Check { name: name.into(), ok: true, detail },
        Err(e) => Check { name: name.into(), ok: false, detail: format!("{e:#}") },
    }
}

fn gb(mib: u64) -> String {
    format!("{:.1} GB", mib as f64 / 1024.0)
}

fn os_check() -> Check {
    let version = sysctl_string("kern.osproductversion").context("cannot read the macOS version");
    let arch = if cfg!(target_arch = "aarch64") { "Apple Silicon" } else { "Intel (untested)" };
    check("os", version.map(|v| format!("macOS {v}, {arch}")))
}

fn cpu_check() -> Check {
    let chip = sysctl_string("machdep.cpu.brand_string").unwrap_or_default();
    check("cpu", Ok(format!("{} logical threads {chip}", logical_cpus()).trim().to_string()))
}

fn ram_check() -> Check {
    check("ram", physical_memory_mb().map(|(t, a)| format!("{} total, {} available", gb(t), gb(a))))
}

fn gpu_check() -> Check {
    check(
        "gpu",
        Ok(match apple_gpu() {
            Some(g) => format!("{} (integrated, unified memory: VRAM requests count as RAM)", g.name),
            None => "not detected; VRAM requests count as RAM".to_string(),
        }),
    )
}

/// Can rigsem read memory and CPU time of a process (its own is enough to prove the call works)?
fn process_check() -> Check {
    let pid = current_process().pid;
    check(
        "process-info",
        usage(pid)
            .map(|u| format!("proc_pid_rusage works ({} used by rigsem)", gb(u.footprint >> 20)))
            .context("proc_pid_rusage failed"),
    )
}

/// Lowering priority is the only soft lever; it needs no privileges.
fn priority_check() -> Check {
    // SAFETY: plain syscall without pointers.
    let nice = unsafe { libc::getpriority(libc::PRIO_PROCESS, 0) };
    let qos = crate::config::Paths::resolve()
        .ok()
        .and_then(|p| crate::config::Config::load(&p.config_file).ok())
        .map(|c| c.macos.qos)
        .unwrap_or_default();
    let band = match qos {
        crate::config::MacosQos::Default => "macos.qos = default (set background to also use the system background band)",
        crate::config::MacosQos::Background => "macos.qos = background: jobs also run in the system background band",
    };
    check(
        "priority",
        Ok(format!(
            "jobs run at nice +10 (or rigsem's own, if higher) with the utility I/O policy (rigsem itself: nice {nice}); {band}"
        )),
    )
}
