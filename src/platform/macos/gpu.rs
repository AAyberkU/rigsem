//! GPU busy % and GPU memory from IOKit, without root.
//!
//! Every `IOAccelerator` service (on Apple Silicon `AGXAccelerator...`) publishes a
//! `PerformanceStatistics` dictionary that any user may read. rigsem takes `Device Utilization %`
//! (0-100) and `In use system memory` (bytes of unified memory the GPU holds). The values are
//! machine-wide. Any failure gives None (fail open).
//!
//! Per-process GPU time comes from the user clients of the accelerator: every process that talks to
//! the GPU holds one or more `AGXDeviceUserClient` objects (children of the AGX accelerator) with
//! `IOUserClientCreator` = "pid 609, WindowServer" and `AppUsage` = an array of dictionaries with
//! `accumulatedGPUTime` in nanoseconds. [`gpu_time_by_pid`] sums that per creator PID in one IOKit
//! walk; the caller takes the delta between two walks. Where no such client exists (Intel/AMD Macs,
//! other class names) it gives None and the GPU load of a job is unmeasured.

use std::collections::HashMap;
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
    /// Returns a `boolean_t` (32-bit): false once the registry changed under the iterator.
    fn IOIteratorIsValid(iterator: MachPort) -> u32;
    fn IOObjectRelease(object: MachPort) -> i32;
    fn IORegistryEntryGetChildIterator(entry: MachPort, plane: *const c_char, iterator: *mut MachPort) -> i32;
    /// Returns a `boolean_t` (32-bit), not a C `bool`.
    fn IOObjectConformsTo(object: MachPort, class_name: *const c_char) -> u32;
    fn IORegistryEntryCreateCFProperty(entry: MachPort, key: CFTypeRef, allocator: CFTypeRef, options: u32) -> CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(alloc: CFTypeRef, c_str: *const c_char, encoding: u32) -> CFTypeRef;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFArrayGetTypeID() -> usize;
    fn CFStringGetTypeID() -> usize;
    fn CFArrayGetCount(array: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
    fn CFStringGetCString(s: CFTypeRef, buffer: *mut c_char, size: isize, encoding: u32) -> bool;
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
pub(super) struct Cf(pub(super) CFTypeRef);

impl Cf {
    pub(super) fn new(p: CFTypeRef) -> Option<Cf> {
        (!p.is_null()).then_some(Cf(p))
    }
    pub(super) fn string(s: &str) -> Option<Cf> {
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
pub(super) fn dict_number(dict: &Cf, key: &str) -> Option<f64> {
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

/// A string stored under `key` in a CFDictionary.
pub(super) fn dict_string(dict: &Cf, key: &str) -> Option<String> {
    let key = Cf::string(key)?;
    // SAFETY: both are valid CF objects; the returned value is borrowed from the dictionary.
    let value = unsafe { CFDictionaryGetValue(dict.0, key.0) };
    if value.is_null() {
        return None;
    }
    // Borrowed, so it must not be released here.
    cf_string(&std::mem::ManuallyDrop::new(Cf(value)))
}

/// A property of a registry entry as an owned CF object.
fn property(entry: MachPort, name: &str) -> Option<Cf> {
    let key = Cf::string(name)?;
    // SAFETY: valid entry and key; a null allocator is the default one. Returns a new reference.
    Cf::new(unsafe { IORegistryEntryCreateCFProperty(entry, key.0, std::ptr::null(), 0) })
}

pub(super) fn is_type(cf: &Cf, id: usize) -> bool {
    // SAFETY: `cf` is a valid CF object.
    unsafe { CFGetTypeID(cf.0) == id }
}

/// A CFString as a Rust string.
pub(super) fn cf_string(cf: &Cf) -> Option<String> {
    // SAFETY: type ids are plain calls.
    if !is_type(cf, unsafe { CFStringGetTypeID() }) {
        return None;
    }
    let mut buf = [0 as c_char; 256];
    // SAFETY: the buffer is 256 bytes and the call NUL-terminates within `size`.
    if !unsafe { CFStringGetCString(cf.0, buf.as_mut_ptr(), buf.len() as isize, K_CF_STRING_ENCODING_UTF8) } {
        return None;
    }
    // SAFETY: NUL-terminated by the call above.
    Some(unsafe { std::ffi::CStr::from_ptr(buf.as_ptr()) }.to_string_lossy().into_owned())
}

/// The PID in an `IOUserClientCreator` string such as "pid 609, WindowServer".
pub fn parse_creator(creator: &str) -> Option<u32> {
    let rest = creator.trim().strip_prefix("pid ")?;
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse().ok()
}

/// Sum of `accumulatedGPUTime` (ns) over the entries of an `AppUsage` array.
fn app_usage_ns(usage: &Cf) -> Option<u64> {
    // SAFETY: type ids are plain calls.
    if !is_type(usage, unsafe { CFArrayGetTypeID() }) {
        return None;
    }
    // SAFETY: `usage` is a CFArray.
    let count = unsafe { CFArrayGetCount(usage.0) };
    let mut total = 0u64;
    for i in 0..count {
        // SAFETY: index in range; the element is borrowed from the array and wrapped without
        // taking ownership below (we never release it).
        let item = unsafe { CFArrayGetValueAtIndex(usage.0, i) };
        // SAFETY: type-checked before use.
        if item.is_null() || unsafe { CFGetTypeID(item) != CFDictionaryGetTypeID() } {
            continue;
        }
        let item = std::mem::ManuallyDrop::new(Cf(item));
        total = total.saturating_add(dict_number(&item, "accumulatedGPUTime").unwrap_or(0.0).max(0.0) as u64);
    }
    Some(total)
}

/// Accumulated GPU time in nanoseconds per creator PID, summed over every `AGXDeviceUserClient`.
/// One IOKit walk. None when IOKit fails, when no such client with `AppUsage` exists (the GPU load
/// of a process is then unmeasured), or when an iterator was invalidated during the walk (a
/// process opened or closed a GPU client): such a walk may have ended early and is not a measurement.
pub fn gpu_time_by_pid() -> Option<HashMap<u32, u64>> {
    // User clients are not registered services (a class match finds none), so walk the children of
    // every accelerator in the service plane, like `ioreg -c AGXDeviceUserClient`.
    let name = CString::new("IOAccelerator").ok()?;
    let class = CString::new("AGXDeviceUserClient").ok()?;
    let plane = CString::new("IOService").ok()?;
    let mut accels: MachPort = 0;
    // SAFETY: the matching dictionary is consumed by the call; `accels` is a valid out-pointer.
    let rc = unsafe { IOServiceGetMatchingServices(0, IOServiceMatching(name.as_ptr()), &mut accels) };
    if rc != 0 || accels == 0 {
        return None;
    }
    let accels = Io(accels);
    let mut by_pid: HashMap<u32, u64> = HashMap::new();
    loop {
        // SAFETY: `accels` is a valid iterator.
        let accel = unsafe { IOIteratorNext(accels.0) };
        if accel == 0 {
            break;
        }
        let accel = Io(accel);
        let mut children: MachPort = 0;
        // SAFETY: valid entry, NUL-terminated plane, valid out-pointer.
        if unsafe { IORegistryEntryGetChildIterator(accel.0, plane.as_ptr(), &mut children) } != 0 || children == 0 {
            continue;
        }
        let children = Io(children);
        loop {
            // SAFETY: `children` is a valid iterator.
            let service = unsafe { IOIteratorNext(children.0) };
            if service == 0 {
                break;
            }
            let service = Io(service);
            // SAFETY: valid object and NUL-terminated class name.
            if unsafe { IOObjectConformsTo(service.0, class.as_ptr()) } == 0 {
                continue;
            }
            let Some(usage) = property(service.0, "AppUsage").as_ref().and_then(app_usage_ns) else { continue };
            let Some(pid) =
                property(service.0, "IOUserClientCreator").as_ref().and_then(cf_string).and_then(|c| parse_creator(&c))
            else {
                continue;
            };
            *by_pid.entry(pid).or_insert(0) += usage;
        }
        // SAFETY: `children` is a valid iterator.
        if unsafe { IOIteratorIsValid(children.0) } == 0 {
            return None;
        }
    }
    // SAFETY: `accels` is a valid iterator.
    if unsafe { IOIteratorIsValid(accels.0) } == 0 {
        return None;
    }
    (!by_pid.is_empty()).then_some(by_pid)
}

/// GPU busy % of a process set: GPU time used in `delta_ns` over `wall_ns` of wall time, capped at 100.
pub fn percent_of(delta_ns: u64, wall_ns: u64) -> f32 {
    if wall_ns == 0 {
        return 0.0;
    }
    (delta_ns as f64 / wall_ns as f64 * 100.0).clamp(0.0, 100.0) as f32
}

/// Per-PID GPU time since `prev` (PIDs missing from `prev` count from 0), as busy % over `wall_ns`.
pub fn percent_by_pid(now: &HashMap<u32, u64>, prev: &HashMap<u32, u64>, wall_ns: u64) -> HashMap<u32, f32> {
    now.iter()
        .map(|(&pid, &ns)| (pid, percent_of(ns.saturating_sub(prev.get(&pid).copied().unwrap_or(0)), wall_ns)))
        .collect()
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
    fn creator_string_parsing() {
        assert_eq!(parse_creator("pid 609, WindowServer"), Some(609));
        assert_eq!(parse_creator("pid 12,Safari Web Content"), Some(12));
        assert_eq!(parse_creator(" pid 7"), Some(7));
        assert_eq!(parse_creator("WindowServer"), None);
        assert_eq!(parse_creator("pid , x"), None);
        assert_eq!(parse_creator(""), None);
    }

    #[test]
    fn delta_to_percent() {
        assert_eq!(percent_of(500_000_000, 1_000_000_000), 50.0);
        assert_eq!(percent_of(0, 1_000_000_000), 0.0);
        assert_eq!(percent_of(5, 0), 0.0);
        assert_eq!(percent_of(3_000_000_000, 1_000_000_000), 100.0);
        let now = HashMap::from([(1, 900), (2, 100), (3, 50)]);
        let prev = HashMap::from([(1, 400), (2, 400)]);
        let p = percent_by_pid(&now, &prev, 1000);
        assert_eq!((p[&1], p[&2], p[&3]), (50.0, 0.0, 5.0));
    }

    #[test]
    fn walk_finds_clients_or_fails_open() {
        match gpu_time_by_pid() {
            Some(m) => {
                assert!(!m.is_empty());
                // WindowServer normally holds GPU time; do not insist on it (headless runners).
                eprintln!("{} processes hold GPU clients", m.len());
            }
            None => eprintln!("no AGXDeviceUserClient on this machine (unmeasured)"),
        }
    }

    #[test]
    fn walk_cost_is_small() {
        let t = std::time::Instant::now();
        for _ in 0..20 {
            let _ = gpu_time_by_pid();
        }
        eprintln!("gpu walk: {:?} each", t.elapsed() / 20);
        assert!(t.elapsed() / 20 < std::time::Duration::from_millis(250));
    }

    #[test]
    fn repeated_reads_do_not_leak_or_fail() {
        let first = read().is_some();
        for _ in 0..200 {
            assert_eq!(read().is_some(), first);
        }
    }
}
