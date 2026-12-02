//! How much unified memory the GPU may use (the Metal working-set limit).
//!
//! On Apple Silicon the GPU cannot take all of RAM. Metal reports the cap as
//! `MTLDevice.recommendedMaxWorkingSetSize`; the user can raise it with
//! `sudo sysctl iogpu.wired_limit_mb=<N>` (0 = the system default). There is no sysctl or IOKit
//! property for the default and Apple documents no formula (measured on an M5 Pro with 24 GB:
//! 18186 MB, 74.0 % of RAM), so rigsem asks Metal. That needs the Objective-C runtime and the Metal
//! framework (system libraries, no crate). Any failure gives None (fail open): nothing is shown.

use std::ffi::{CString, c_char, c_void};
use std::sync::OnceLock;

#[link(name = "objc")]
unsafe extern "C" {
    fn sel_registerName(name: *const c_char) -> *mut c_void;
    /// Declared without arguments; it is cast to the real signature at each call.
    fn objc_msgSend();
}

#[link(name = "Metal", kind = "framework")]
unsafe extern "C" {
    /// Returns a +1 retained `id<MTLDevice>`, or null when the Mac has no Metal device.
    fn MTLCreateSystemDefaultDevice() -> *mut c_void;
}

/// The limit in MiB, read once per process. None = unknown. Not for Intel Macs, which have no
/// unified GPU entry in rigsem.
pub fn working_set_limit_mb() -> Option<u64> {
    static LIMIT: OnceLock<Option<u64>> = OnceLock::new();
    *LIMIT.get_or_init(|| {
        if !cfg!(target_arch = "aarch64") {
            return None;
        }
        // The sysctl wins when set; Metal is only asked for the default.
        let sysctl = super::sysctl_u64("iogpu.wired_limit_mb").unwrap_or(0);
        resolve_limit_mb(sysctl, if sysctl > 0 { None } else { metal_recommended_bytes() })
    })
}

/// The explicit sysctl value (MiB) when non-zero, else Metal's bytes converted to MiB.
pub(super) fn resolve_limit_mb(sysctl_mb: u64, metal_bytes: Option<u64>) -> Option<u64> {
    if sysctl_mb > 0 {
        return Some(sysctl_mb);
    }
    metal_bytes.map(super::mib).filter(|&m| m > 0)
}

fn metal_recommended_bytes() -> Option<u64> {
    let size_sel = CString::new("recommendedMaxWorkingSetSize").ok()?;
    let release_sel = CString::new("release").ok()?;
    // SAFETY: `MTLCreateSystemDefaultDevice` follows the create rule: we own one reference and
    // release it below. `objc_msgSend` is cast to the signatures of the two messages sent:
    // `- (NSUInteger)recommendedMaxWorkingSetSize` and `- (oneway void)release`. Selector names
    // are NUL-terminated.
    unsafe {
        let device = MTLCreateSystemDefaultDevice();
        if device.is_null() {
            return None;
        }
        let msg: unsafe extern "C" fn() = objc_msgSend;
        let get: unsafe extern "C" fn(*mut c_void, *mut c_void) -> u64 = std::mem::transmute(msg);
        let rel: unsafe extern "C" fn(*mut c_void, *mut c_void) = std::mem::transmute(msg);
        let bytes = get(device, sel_registerName(size_sel.as_ptr()));
        rel(device, sel_registerName(release_sel.as_ptr()));
        Some(bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sysctl_value_wins_when_set() {
        assert_eq!(resolve_limit_mb(20480, Some(19_069_665_280)), Some(20480));
        assert_eq!(resolve_limit_mb(20480, None), Some(20480));
    }

    #[test]
    fn metal_value_is_the_default() {
        assert_eq!(resolve_limit_mb(0, Some(19_069_665_280)), Some(18186));
    }

    #[test]
    fn unknown_stays_unknown() {
        assert_eq!(resolve_limit_mb(0, None), None);
        assert_eq!(resolve_limit_mb(0, Some(0)), None);
        assert_eq!(resolve_limit_mb(0, Some(1000)), None);
    }

    /// Smoke test on a real Apple Silicon Mac: a plausible limit (1 GB up to the machine's RAM).
    #[test]
    #[cfg(target_arch = "aarch64")]
    fn probe_returns_a_plausible_value() {
        let ram = super::super::probe::physical_memory_mb().expect("ram").0;
        let limit = working_set_limit_mb().expect("a Metal device on this Mac");
        assert!((1024..=ram).contains(&limit), "limit {limit} MB, RAM {ram} MB");
    }
}
