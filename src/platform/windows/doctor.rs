//! Platform checks for `rigsem doctor`. Each check reports instead of failing.

use super::super::{Check, LaunchOptions};
use super::gpu::{self, ADAPTER_DEDICATED, PROCESS_DEDICATED};
use super::pdh::Query;
use super::probe::logical_cpus;
use super::process::os_version;
use anyhow::{Context, Result};
use windows::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};

pub fn doctor(cfg: &crate::config::Config) -> Vec<Check> {
    let mut checks = vec![os_check(), cpu_check(), ram_check()];
    let selected = gpu_checks(&mut checks, cfg.vram.adapter.as_deref());
    checks.push(pdh_adapter_check(selected.as_deref()));
    checks.push(pdh_process_check(selected.is_some()));
    checks.push(job_check());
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
    check(
        "os",
        os_version().context("RtlGetVersion failed").map(|(major, minor, build)| {
            let marketing = if major == 10 && build >= 22_000 { " (Windows 11)" } else { "" };
            format!("Windows {major}.{minor}.{build}{marketing}")
        }),
    )
}

fn cpu_check() -> Check {
    check("cpu", Ok(format!("{} logical threads", logical_cpus())))
}

fn ram_check() -> Check {
    let mut status = MEMORYSTATUSEX { dwLength: size_of::<MEMORYSTATUSEX>() as u32, ..Default::default() };
    // SAFETY: `status` is a valid MEMORYSTATUSEX with dwLength set.
    let result = unsafe { GlobalMemoryStatusEx(&mut status) }
        .context("GlobalMemoryStatusEx")
        .map(|()| format!("{} total, {} available", gb(status.ullTotalPhys >> 20), gb(status.ullAvailPhys >> 20)));
    check("ram", result)
}

/// One check per adapter; returns the adapter id rigsem would manage by default.
fn gpu_checks(checks: &mut Vec<Check>, wanted: Option<&str>) -> Option<String> {
    let adapters = match gpu::list_gpus() {
        Ok(a) => a,
        Err(e) => {
            checks.push(check("gpu", Err(e)));
            return None;
        }
    };
    if adapters.is_empty() {
        checks.push(check("gpu", Ok("no hardware GPU found; VRAM requests count as RAM".into())));
        return None;
    }
    let chosen = gpu::select(adapters.clone(), wanted);
    let selected = chosen.as_ref().map(|g| g.adapter_id.clone());
    checks.extend(super::super::adapter_warning(
        wanted,
        adapters.iter().map(|a| a.name.as_str()),
        chosen.as_ref().map(|g| g.name.as_str()),
    ));
    for a in adapters {
        let kind = if a.integrated { "integrated" } else { "discrete" };
        let mark = if selected.as_deref() == Some(a.adapter_id.as_str()) { ", default" } else { "" };
        let detail = format!("{}: {} dedicated, {kind}{mark} ({})", a.name, gb(a.dedicated_total_mb), a.adapter_id);
        checks.push(check("gpu", Ok(detail)));
    }
    selected
}

fn pdh_adapter_check(adapter: Option<&str>) -> Check {
    let Some(adapter) = adapter else {
        return check("pdh gpu adapter memory", Ok("skipped (no GPU)".into()));
    };
    let result = (|| {
        let query = Query::open()?;
        let counter = query.add(ADAPTER_DEDICATED)?;
        query.collect()?;
        let samples = query.read(&counter)?;
        anyhow::ensure!(
            samples.iter().any(|s| s.name.to_ascii_lowercase().starts_with(adapter)),
            "no counter instance for {adapter}"
        );
        Ok(format!("{} in use", gb(super::mib_f64(gpu::adapter_bytes(&samples, adapter)))))
    })();
    check("pdh gpu adapter memory", result)
}

/// Per-process GPU counters exist only with a GPU; without one the check is skipped.
fn pdh_process_check(gpu_found: bool) -> Check {
    if !gpu_found {
        return check("pdh gpu process memory", Ok("skipped (no GPU)".into()));
    }
    let result = (|| {
        let query = Query::open()?;
        let counter = query.add(PROCESS_DEDICATED)?;
        query.collect()?;
        let n = query.read(&counter)?.iter().filter(|s| s.name.starts_with("pid_")).count();
        anyhow::ensure!(n > 0, "no per-process GPU memory instances");
        Ok(format!("{n} process instances readable"))
    })();
    check("pdh gpu process memory", result)
}

fn job_check() -> Check {
    let result = super::job::create_job(&LaunchOptions::default())
        .map(drop)
        .map(|()| "can create job objects with a Below Normal priority limit".to_string());
    check("job objects", result)
}

#[cfg(test)]
mod tests {
    #[test]
    fn doctor_reports() {
        let checks = super::doctor(&crate::config::Config::default());
        for c in &checks {
            eprintln!("{} {}: {}", if c.ok { "ok  " } else { "FAIL" }, c.name, c.detail);
        }
        for name in ["os", "cpu", "ram", "job objects"] {
            assert!(checks.iter().any(|c| c.name == name && c.ok), "{name}: {checks:?}");
        }
    }

    #[test]
    fn gpu_counters_are_skipped_without_a_gpu() {
        for c in [super::pdh_process_check(false), super::pdh_adapter_check(None)] {
            assert!(c.ok && c.detail == "skipped (no GPU)", "{c:?}");
        }
    }
}
