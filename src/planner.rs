//! Job kinds and plans: what a job is called and how much it reserves. Pure logic.
//! OWNER: CLI agent. See docs/DESIGN.md "Kinds" and "Planning".

use crate::config::Config;
use crate::types::{Declared, GpuClass, Plan, RunRecord};

/// Derive a stable kind from a command line, e.g.
/// `cargo build --release` -> "cargo:build", `python tools/gen_level.py --n 3` -> "python:gen_level.py",
/// `C:\x\ffmpeg.exe -i a.mp4 b.webm` -> "ffmpeg", `bash -c "npm run build && x"` -> "npm:run:build".
pub fn derive_kind(_program: &str, _args: &[String]) -> String {
    todo!("cli: planner::derive_kind")
}

/// Same as `derive_kind` for a whole shell command string (used by the hook).
pub fn derive_kind_from_shell(_command: &str) -> String {
    todo!("cli: planner::derive_kind_from_shell")
}

/// Build the plan from the declaration, the kind's recent runs (newest first) and the config.
pub fn plan(_kind: &str, _declared: &Declared, _history: &[RunRecord], _cfg: &Config) -> Plan {
    todo!("cli: planner::plan")
}

/// Parse sizes like "4G", "4GB", "512M", "1.5g", "800mb"; a bare number means GiB.
pub fn parse_size_mb(_s: &str) -> Result<u64, String> {
    todo!("cli: planner::parse_size_mb")
}

pub fn parse_gpu_class(_s: &str) -> Result<GpuClass, String> {
    todo!("cli: planner::parse_gpu_class")
}
