//! GPU busy % and GPU memory from IOKit, without root.
//!
//! Every `IOAccelerator` service (on Apple Silicon `AGXAccelerator...`) publishes a
//! `PerformanceStatistics` dictionary that any user may read. rigsem takes `Device Utilization %`
//! (0-100) and `In use system memory` (bytes of unified memory the GPU holds). The values are
//! machine-wide: macOS has no per-process GPU counter. Any failure gives None (fail open).

use std::ffi::{CString, c_char, c_void};

type CFTypeRef = *const c_void;
type MachPort = u32;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_NUMBER_SINT64_TYPE: isize = 4;
const K_CF_NUMBER_FLOAT64_TYPE: isize = 6;

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(main_port: MachPort, matching: *mut c_void, iterator: *mut MachPort) -> i32;
    fn IOIteratorNext(iterator: MachPort) -> MachPort;
    fn IOObjectRelease(object: MachPort) -> i32;
    fn IORegistryEntryCreateCFProperty(entry: MachPort, key: CFTypeRef, allocator: CFTypeRef, options: u32) -> CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(alloc: CFTypeRef, c_str: *const c_char, encoding: u32) -> CFTypeRef;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFNumberGetTypeID() -> usize;
    fn CFGetTypeID(cf: CFTypeRef) -> usize;
    fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFNumberGetValue(number: CFTypeRef, the_type: isize, value: *mut c_void) -> bool;
    fn CFRelease(cf: CFTypeRef);
}

/// One reading of the GPU counters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GpuStats {
    /// `Device Utilization %`, clamped to 0-100.
    pub busy_percent: f32,
    /// `In use system memory` in MiB: unified memory the GPU currently holds.
    pub memory_mb: u64,
}

/// Owns a CoreFoundation object and releases it on drop.
struct Cf(CFTypeRef);

impl Cf {
    fn new(p: CFTypeRef) -> Option<Cf> {
        (!p.is_null()).then_some(Cf(p))
    }
    fn string(s: &str) -> Option<Cf> {
        let c = CString::new(s).ok()?;
        // SAFETY: `c` is NUL-terminated; a null allocator means the default one.
        Cf::new(unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8) })
    }
}

impl Drop for Cf {
    fn drop(&mut self) {
        // SAFETY: we own one reference to this object.
        unsafe { CFRelease(self.0) };
    }
}

/// An IOKit object (service or iterator), released on drop.
struct Io(MachPort);

impl Drop for Io {
    fn drop(&mut self) {
        // SAFETY: we own one reference to this object.
        unsafe { IOObjectRelease(self.0) };
    }
}

/// A number stored under `key` in a CFDictionary, as f64.
fn dict_number(dict: &Cf, key: &str) -> Option<f64> {
    let key = Cf::string(key)?;
    // SAFETY: both are valid CF objects; the returned value is borrowed from the dictionary.
    let value = unsafe { CFDictionaryGetValue(dict.0, key.0) };
    // SAFETY: type-checked before use.
    if value.is_null() || unsafe { CFGetTypeID(value) != CFNumberGetTypeID() } {
        return None;
    }
    let mut int = 0i64;
    // SAFETY: `int` holds a SInt64.
    if unsafe { CFNumberGetValue(value, K_CF_NUMBER_SINT64_TYPE, (&mut int as *mut i64).cast()) } {
        return Some(int as f64);
    }
    let mut float = 0f64;
    // SAFETY: `float` holds a Float64.
    unsafe { CFNumberGetValue(value, K_CF_NUMBER_FLOAT64_TYPE, (&mut float as *mut f64).cast()) }.then_some(float)
}

/// Read the counters of the first accelerator that has a utilisation value. None if IOKit has no
/// such service or key.
pub fn read() -> Option<GpuStats> {
    let name = CString::new("IOAccelerator").ok()?;
    let mut iter: MachPort = 0;
    // SAFETY: the matching dictionary is consumed by the call; `iter` is a valid out-pointer.
    // Port 0 is the default main port.
    let rc = unsafe { IOServiceGetMatchingServices(0, IOServiceMatching(name.as_ptr()), &mut iter) };
    if rc != 0 || iter == 0 {
        return None;
    }
    let iter = Io(iter);
    let key = Cf::string("PerformanceStatistics")?;
    loop {
        // SAFETY: `iter` is a valid iterator.
        let service = unsafe { IOIteratorNext(iter.0) };
        if service == 0 {
            return None;
        }
        let service = Io(service);
        // SAFETY: valid service and key; a null allocator is the default one. Returns a new reference.
        let stats = unsafe { IORegistryEntryCreateCFProperty(service.0, key.0, std::ptr::null(), 0) };
        let Some(stats) = Cf::new(stats) else { continue };
        // SAFETY: type-checked before use.
        if unsafe { CFGetTypeID(stats.0) != CFDictionaryGetTypeID() } {
            continue;
        }
        let Some(busy) = dict_number(&stats, "Device Utilization %") else { continue };
        let memory = dict_number(&stats, "In use system memory").unwrap_or(0.0).max(0.0);
        return Some(GpuStats { busy_percent: busy.clamp(0.0, 100.0) as f32, memory_mb: (memory as u64) >> 20 });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_busy_percent_or_fails_open() {
        // Apple Silicon always has an accelerator; elsewhere (CI VMs) None is the fail-open path.
        match read() {
            Some(s) => assert!((0.0..=100.0).contains(&s.busy_percent), "{s:?}"),
            None => eprintln!("no IOAccelerator statistics on this machine"),
        }
    }

    #[test]
    fn repeated_reads_do_not_leak_or_fail() {
        let first = read().is_some();
        for _ in 0..200 {
            assert_eq!(read().is_some(), first);
        }
    }
}
