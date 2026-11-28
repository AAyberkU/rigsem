//! `rigsem doctor` checks. Each check reports instead of failing.

use super::gpu::{self, Vendor};
use super::job::{BACKGROUND_NICE, own_nice};
use super::probe::{cgroup_limit, physical_memory_mb};
use super::process::memory_bytes;
use super::{logical_cpus, nvml, read};
use crate::platform::Check;
use anyhow::{Context, Result};

pub fn doctor() -> Vec<Check> {
    let mut checks = vec![os_check(), cpu_check(), ram_check()];
    let adapters = gpu::adapters();
    let selected = gpu::select(adapters.clone(), None).map(|a| a.slot);
    if adapters.is_empty() {
        checks.push(check("gpu", Ok("no supported GPU found; VRAM requests count as RAM".into())));
    }
    for a in &adapters {
        let kind = if a.info.integrated { "integrated" } else { "discrete" };
        let mark = if selected.as_deref() == Some(a.slot.as_str()) { ", default" } else { "" };
        let detail =
            format!("{}: {} dedicated, {kind}{mark} ({})", a.info.name, gb(a.info.dedicated_total_mb), a.info.adapter_id);
        checks.push(check("gpu", Ok(detail)));
    }
    if let Some(c) = nvml_check(&adapters) {
        checks.push(c);
    }
    checks.push(gpu_load_check(adapters.iter().find(|a| selected.as_deref() == Some(a.slot.as_str()))));
    checks.push(process_check());
    checks.push(priority_check());
    checks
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
    let kernel = read("/proc/sys/kernel/osrelease").map(|s| s.trim().to_string()).context("cannot read the kernel version");
    let distro = read("/etc/os-release")
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("PRETTY_NAME=").map(|v| v.trim_matches('"').to_string())));
    check("os", kernel.map(|k| format!("Linux {k}{}", distro.map(|d| format!(", {d}")).unwrap_or_default())))
}

fn cpu_check() -> Check {
    let model = read("/proc/cpuinfo")
        .and_then(|t| {
            t.lines().find_map(|l| l.strip_prefix("model name")?.split_once(':').map(|(_, v)| v.trim().to_string()))
        })
        .unwrap_or_default();
    check("cpu", Ok(format!("{} logical threads {model}", logical_cpus()).trim().to_string()))
}

fn ram_check() -> Check {
    let limit = cgroup_limit().map(|l| format!(" (cgroup limit {})", gb(l.limit_bytes >> 20))).unwrap_or_default();
    check("ram", physical_memory_mb().map(|(t, a)| format!("{} total, {} available{limit}", gb(t), gb(a))))
}

/// NVIDIA cards need NVML. Reported when NVML loads or when the PCI bus shows an NVIDIA GPU.
fn nvml_check(adapters: &[gpu::Adapter]) -> Option<Check> {
    let nvidia_on_pci = gpu::drm_cards().iter().any(|c| c.driver == "nvidia") || pci_has_nvidia_display();
    if !nvml::available() {
        return nvidia_on_pci.then(|| {
            check("nvml", Err(anyhow::anyhow!("NVIDIA GPU present but libnvidia-ml.so.1 not loadable; its VRAM is unknown")))
        });
    }
    let Some(s) = nvml::session() else {
        return nvidia_on_pci.then(|| check("nvml", Err(anyhow::anyhow!("NVML loaded but nvmlInit failed"))));
    };
    let driver = s.driver_version().unwrap_or_else(|| "unknown".into());
    let Some(a) = adapters.iter().find(|a| a.vendor == Vendor::Nvidia) else {
        return Some(check("nvml", Ok(format!("driver {driver}, no GPU"))));
    };
    let procs = s.process_memory(&a.slot).map_or("per-process memory not readable".into(), |m| {
        format!("per-process memory readable ({} processes)", m.len())
    });
    Some(check("nvml", Ok(format!("driver {driver}, {procs}"))))
}

fn pci_has_nvidia_display() -> bool {
    let Ok(dir) = std::fs::read_dir("/sys/bus/pci/devices") else { return false };
    dir.filter_map(Result::ok).any(|e| {
        let vendor = read(e.path().join("vendor")).unwrap_or_default();
        let class = read(e.path().join("class")).unwrap_or_default();
        vendor.trim() == "0x10de" && class.trim().starts_with("0x03")
    })
}

/// How a job's GPU memory and busy % are measured on the default adapter (informational).
fn gpu_load_check(selected: Option<&gpu::Adapter>) -> Check {
    let Some(a) = selected else { return check("gpu-load", Ok("skipped (no GPU)".into())) };
    let detail = match a.vendor {
        Vendor::Nvidia if gpu::suspended(&a.slot) => "NVML per-process memory and utilisation (GPU asleep now)".into(),
        Vendor::Nvidia => match nvml::session().and_then(|s| s.process_util(&a.slot, 0)) {
            Some(_) => "NVML per-process memory and utilisation".to_string(),
            None => "NVML per-process memory; utilisation not supported, a job's GPU load is unmeasured".to_string(),
        },
        Vendor::Amd | Vendor::Intel => {
            "DRM fdinfo per-process memory and engine time (unmeasured when the driver has no engine times)".to_string()
        }
    };
    check("gpu-load", Ok(detail))
}

/// Can rigsem read memory of a process (its own is enough to prove /proc works)?
fn process_check() -> Check {
    let pid = std::process::id();
    check(
        "process-info",
        memory_bytes(pid)
            .map(|b| format!("/proc smaps_rollup works ({} used by rigsem)", gb(b >> 20)))
            .context("cannot read /proc"),
    )
}

/// Lowering priority is the only soft lever; it needs no privileges. With autogroup scheduling
/// and no cpu cgroup controller, nice only ranks the job against its own session.
fn priority_check() -> Check {
    let autogroup = read("/proc/sys/kernel/sched_autogroup_enabled").is_some_and(|s| s.trim() == "1");
    let cpu_controller = read("/proc/self/cgroup")
        .and_then(|t| t.lines().find_map(|l| l.strip_prefix("0::").map(str::to_string)))
        .is_some_and(|path| cpu_controller_on_path(&path));
    let note =
        if autogroup && !cpu_controller { "; autogroup is on, so nice only ranks the job within its session" } else { "" };
    check(
        "priority",
        Ok(format!(
            "jobs run at nice +{BACKGROUND_NICE} (or rigsem's own, if higher) and best-effort I/O level 7 (rigsem itself: nice {}){note}",
            own_nice()
        )),
    )
}

/// Is the cpu controller enabled for some ancestor of `path` (then the scheduler groups tasks by
/// cgroup and autogroup does not apply)?
fn cpu_controller_on_path(path: &str) -> bool {
    let root = std::path::Path::new("/sys/fs/cgroup");
    let mut dir = root.join(path.trim().trim_start_matches('/'));
    while dir.pop() && dir.starts_with(root) {
        if read(dir.join("cgroup.subtree_control")).is_some_and(|s| s.split_whitespace().any(|c| c == "cpu")) {
            return true;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    #[test]
    fn doctor_reports() {
        let checks = super::doctor();
        for c in &checks {
            eprintln!("{} {}: {}", if c.ok { "ok  " } else { "FAIL" }, c.name, c.detail);
        }
        for name in ["os", "cpu", "ram", "gpu-load", "process-info", "priority"] {
            assert!(checks.iter().any(|c| c.name == name && c.ok), "{name}: {checks:?}");
        }
    }
}
