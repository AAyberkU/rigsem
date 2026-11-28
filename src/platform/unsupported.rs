//! Placeholder for systems without a port yet. Compiles everywhere; every call that needs the
//! OS returns an error. A Linux port replaces this with a real module (see CONTRIBUTING.md).

use super::{Check, LaunchOptions};
use crate::types::{GpuInfo, JobSample, ProcId, SystemSnapshot};
use anyhow::{Result, bail};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

const MSG: &str = "rigsem supports only Windows so far; a port for this OS is welcome (see CONTRIBUTING.md)";

pub struct Probe;

impl Probe {
    pub fn new(_cfg: &crate::config::Config) -> Result<Probe> {
        bail!(MSG)
    }
    pub fn snapshot(&mut self) -> Result<SystemSnapshot> {
        bail!(MSG)
    }
    pub fn detect_game(&mut self, _exclude: &[u32]) -> Result<Option<String>> {
        bail!(MSG)
    }
}

pub struct Job;

impl Job {
    pub fn spawn(_program: &Path, _args: &[OsString], _opts: &LaunchOptions) -> Result<Job> {
        bail!(MSG)
    }
    pub fn root(&self) -> ProcId {
        ProcId { pid: 0, start_time: 0 }
    }
    pub fn wait_timeout(&mut self, _timeout: Duration) -> Result<Option<i32>> {
        bail!(MSG)
    }
    pub fn sample(&mut self, _with_gpu: bool) -> Result<JobSample> {
        bail!(MSG)
    }
}

pub fn current_process() -> ProcId {
    ProcId { pid: std::process::id(), start_time: 0 }
}

pub fn is_alive(p: &ProcId) -> bool {
    p.pid == std::process::id()
}

pub fn resolve_program(name: &str) -> Option<PathBuf> {
    let p = Path::new(name);
    if p.components().count() > 1 {
        return p.exists().then(|| p.to_path_buf());
    }
    std::env::split_paths(&std::env::var_os("PATH")?).map(|d| d.join(name)).find(|c| c.is_file())
}

pub fn ignore_ctrl_c() {}

pub fn list_gpus() -> Result<Vec<GpuInfo>> {
    bail!(MSG)
}

pub fn doctor() -> Vec<Check> {
    vec![Check { name: "platform".into(), ok: false, detail: MSG.into() }]
}
