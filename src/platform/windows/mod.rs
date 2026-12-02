//! Windows implementation. See docs/DESIGN.md "Platform layer".
//!
//! Layout:
//! - `process`: process handles, identity, priorities, Ctrl+C, the ntdll imports.
//! - `resolve`: PATH/PATHEXT program lookup.
//! - `pdh`: RAII wrappers around Performance Data Helper queries.
//! - `gpu`: DXGI adapter enumeration and the per-process GPU counters.
//! - `probe`: machine snapshot and game detection.
//! - `job`: job objects, spawning and sampling a process tree.
//! - `doctor`: `rigsem doctor` checks.

mod doctor;
mod gpu;
mod job;
mod pdh;
mod probe;
mod process;
mod resolve;

pub use doctor::doctor;
pub use gpu::list_gpus;
pub use job::{Job, plain_command};
pub use probe::Probe;
pub use process::{ancestors, current_process, ignore_ctrl_c, is_alive};
pub use resolve::resolve_program;

/// Bytes in one MiB, the memory unit rigsem uses internally.
const MIB: u64 = 1024 * 1024;

/// Whole MiB in `bytes` (rounded down).
fn mib(bytes: u64) -> u64 {
    bytes / MIB
}

/// Whole MiB in a PDH byte count, which arrives as a double. Negative or NaN reads as 0.
fn mib_f64(bytes: f64) -> u64 {
    if bytes.is_finite() && bytes > 0.0 { (bytes / MIB as f64) as u64 } else { 0 }
}
