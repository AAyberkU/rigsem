//! Windows implementation. OWNER: platform agent. See docs/DESIGN.md "Platform layer".

use super::{Check, LaunchOptions};
use crate::types::{GpuInfo, JobSample, ProcId, SystemSnapshot};
use anyhow::Result;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub struct Probe {}

impl Probe {
    pub fn new(_cfg: &crate::config::Config) -> Result<Probe> {
        todo!("platform: Probe::new")
    }
    pub fn snapshot(&mut self) -> Result<SystemSnapshot> {
        todo!("platform: Probe::snapshot")
    }
    pub fn detect_game(&mut self, _exclude: &[u32]) -> Result<Option<String>> {
        todo!("platform: Probe::detect_game")
    }
}

pub struct Job {}

impl Job {
    pub fn spawn(_program: &Path, _args: &[OsString], _opts: &LaunchOptions) -> Result<Job> {
        todo!("platform: Job::spawn")
    }
    pub fn root(&self) -> ProcId {
        todo!("platform: Job::root")
    }
    pub fn wait_timeout(&mut self, _timeout: Duration) -> Result<Option<i32>> {
        todo!("platform: Job::wait_timeout")
    }
    pub fn sample(&mut self, _with_gpu: bool) -> Result<JobSample> {
        todo!("platform: Job::sample")
    }
}

pub fn current_process() -> ProcId {
    todo!("platform: current_process")
}

pub fn is_alive(_p: &ProcId) -> bool {
    todo!("platform: is_alive")
}

pub fn resolve_program(_name: &str) -> Option<PathBuf> {
    todo!("platform: resolve_program")
}

pub fn ignore_ctrl_c() {
    todo!("platform: ignore_ctrl_c")
}

pub fn list_gpus() -> Result<Vec<GpuInfo>> {
    todo!("platform: list_gpus")
}

pub fn doctor() -> Vec<Check> {
    todo!("platform: doctor")
}
