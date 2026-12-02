//! macOS implementation. See docs/DESIGN.md "Platform layer".
//!
//! Layout:
//! - `process`: libproc wrappers (identity, memory, CPU time, process list), Ctrl+C, resolve.
//! - `gpu`: GPU busy % and memory from IOKit (no root).
//! - `gpu_limit`: the GPU working-set limit (sysctl, else Metal through the Objective-C runtime).
//! - `probe`: machine snapshot (RAM, CPUs, the Apple GPU) and game detection.
//! - `power`: thermal pressure, power source, battery charge and Low Power Mode (for `[power]`).
//! - `job`: spawning a child with soft background priorities and sampling its process tree.
//! - `awake`: the power assertion that keeps the Mac awake while a job runs (on by default).
//! - `doctor`: `rigsem doctor` checks and the GPU entry.
//!
//! Apple Silicon has one pool of unified memory, so the GPU is reported as an integrated
//! adapter: VRAM requests are charged to RAM by the admission rules.

mod awake;
mod doctor;
mod gpu;
mod gpu_limit;
mod job;
mod power;
mod probe;
mod process;

pub use awake::KeepAwake;
pub use doctor::{doctor, list_gpus};
pub use gpu_limit::working_set_limit_mb as gpu_working_set_limit_mb;
pub use job::{Job, plain_command};
pub use probe::Probe;
pub use process::{ancestors, current_process, ignore_ctrl_c, is_alive, resolve_program};

use std::ffi::CString;

/// Bytes in one MiB, the memory unit rigsem uses internally.
const MIB: u64 = 1024 * 1024;

/// Whole MiB in `bytes` (rounded down).
fn mib(bytes: u64) -> u64 {
    bytes / MIB
}

/// Read a numeric sysctl by name, e.g. `hw.memsize`. None when it does not exist or has another size.
fn sysctl_u64(name: &str) -> Option<u64> {
    let name = CString::new(name).ok()?;
    let mut value = 0u64;
    let mut len = size_of::<u64>();
    // SAFETY: `value` is a valid buffer of `len` bytes; the name is NUL-terminated.
    let rc =
        unsafe { libc::sysctlbyname(name.as_ptr(), (&mut value as *mut u64).cast(), &mut len, std::ptr::null_mut(), 0) };
    if rc != 0 {
        return None;
    }
    // Some sysctls are 32-bit integers.
    match len {
        8 => Some(value),
        4 => Some(u64::from(value as u32)),
        _ => None,
    }
}

/// Read a string sysctl by name, e.g. `machdep.cpu.brand_string`.
fn sysctl_string(name: &str) -> Option<String> {
    let name = CString::new(name).ok()?;
    let mut len = 0usize;
    // SAFETY: a null buffer asks for the needed length.
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) };
    if rc != 0 || len == 0 {
        return None;
    }
    let mut buf = vec![0u8; len];
    // SAFETY: `buf` has `len` bytes.
    let rc = unsafe { libc::sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) };
    if rc != 0 {
        return None;
    }
    buf.truncate(len);
    while buf.last() == Some(&0) {
        buf.pop();
    }
    String::from_utf8(buf).ok()
}

/// Logical CPUs (`hw.logicalcpu`), never 0.
fn logical_cpus() -> u32 {
    sysctl_u64("hw.logicalcpu")
        .and_then(|n| u32::try_from(n).ok())
        .filter(|&n| n > 0)
        .unwrap_or_else(|| std::thread::available_parallelism().map_or(1, |n| n.get() as u32))
}
