//! Heat and power state, read without Objective-C and without a subprocess.
//!
//! - Thermal pressure: the notify key `com.apple.system.thermalpressurelevel`, read with
//!   `notify_register_check` + `notify_get_state` (libSystem). Values are `OSThermalPressureLevel`
//!   on macOS: 0 nominal, 1 moderate, 2 heavy, 3 trapping, 4 sleeping (see
//!   `libkern/OSThermalNotification.h`). They map to `ProcessInfo.thermalState` as nominal, fair,
//!   serious, critical.
//! - Power source and charge: IOKit `IOPSCopyPowerSourcesInfo`, `IOPSGetProvidingPowerSourceType`
//!   and the description of the `InternalBattery` source.
//! - Low Power Mode: the notify key `com.apple.system.lowpowermode` (0 or 1), which powerd sets and
//!   which backs `ProcessInfo.isLowPowerModeEnabled`. It is not documented, so an unexpected value
//!   counts as unknown.
//!
//! Every failure gives None for that field (fail open: an unknown value never holds a job).

use super::gpu::{Cf, dict_number, dict_string};
use crate::types::PowerState;
use std::ffi::{CString, c_char, c_int, c_void};

const THERMAL_KEY: &str = "com.apple.system.thermalpressurelevel";
const LOW_POWER_KEY: &str = "com.apple.system.lowpowermode";
const NOTIFY_STATUS_OK: u32 = 0;
const BATTERY_POWER: &str = "Battery Power";

type CFTypeRef = *const c_void;

unsafe extern "C" {
    fn notify_register_check(name: *const c_char, out_token: *mut c_int) -> u32;
    fn notify_get_state(token: c_int, state: *mut u64) -> u32;
    fn notify_cancel(token: c_int) -> u32;
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPSCopyPowerSourcesInfo() -> CFTypeRef;
    fn IOPSCopyPowerSourcesList(blob: CFTypeRef) -> CFTypeRef;
    fn IOPSGetPowerSourceDescription(blob: CFTypeRef, source: CFTypeRef) -> CFTypeRef;
    fn IOPSGetProvidingPowerSourceType(blob: CFTypeRef) -> CFTypeRef;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFArrayGetCount(array: CFTypeRef) -> isize;
    fn CFArrayGetValueAtIndex(array: CFTypeRef, index: isize) -> CFTypeRef;
}

/// The state of a notify key, which powerd and thermald keep current. None when it cannot be read.
fn notify_state(key: &str) -> Option<u64> {
    let name = CString::new(key).ok()?;
    let mut token: c_int = 0;
    // SAFETY: the name is NUL-terminated and `token` is a valid out-pointer.
    if unsafe { notify_register_check(name.as_ptr(), &mut token) } != NOTIFY_STATUS_OK {
        return None;
    }
    let mut state = 0u64;
    // SAFETY: `token` was just registered; `state` is a valid out-pointer.
    let rc = unsafe { notify_get_state(token, &mut state) };
    // SAFETY: cancels the token registered above.
    unsafe { notify_cancel(token) };
    (rc == NOTIFY_STATUS_OK).then_some(state)
}

/// Thermal pressure 0-4, None when unreadable or out of range.
pub fn thermal_level() -> Option<u8> {
    notify_state(THERMAL_KEY).filter(|l| *l <= 4).map(|l| l as u8)
}

/// Is Low Power Mode on? None when the key is unreadable or holds something other than 0 or 1.
pub fn low_power_mode() -> Option<bool> {
    match notify_state(LOW_POWER_KEY)? {
        0 => Some(false),
        1 => Some(true),
        _ => None,
    }
}

/// Power source and the internal battery's charge: (on battery, percent). A Mac without a
/// battery reports AC power and no charge.
pub fn battery() -> (Option<bool>, Option<u8>) {
    // SAFETY: returns a new reference or null.
    let Some(info) = Cf::new(unsafe { IOPSCopyPowerSourcesInfo() }) else {
        return (None, None);
    };
    // SAFETY: `info` is valid; the result is borrowed from it (a "Get" function).
    let providing = unsafe { IOPSGetProvidingPowerSourceType(info.0) };
    let on_battery = if providing.is_null() { None } else { dict_free_string(providing).map(|s| s == BATTERY_POWER) };
    (on_battery, internal_battery_percent(&info))
}

/// A borrowed CFString as a Rust string.
fn dict_free_string(s: CFTypeRef) -> Option<String> {
    super::gpu::cf_string(&std::mem::ManuallyDrop::new(Cf(s)))
}

fn internal_battery_percent(info: &Cf) -> Option<u8> {
    // SAFETY: `info` is valid; returns a new CFArray reference or null.
    let list = Cf::new(unsafe { IOPSCopyPowerSourcesList(info.0) })?;
    // SAFETY: `list` is a CFArray.
    let count = unsafe { CFArrayGetCount(list.0) };
    for i in 0..count {
        // SAFETY: index in range; the element is borrowed from the array.
        let source = unsafe { CFArrayGetValueAtIndex(list.0, i) };
        if source.is_null() {
            continue;
        }
        // SAFETY: `info` and `source` are valid; the description is borrowed from `info`.
        let desc = unsafe { IOPSGetPowerSourceDescription(info.0, source) };
        if desc.is_null() {
            continue;
        }
        let desc = std::mem::ManuallyDrop::new(Cf(desc));
        if dict_string(&desc, "Type").as_deref() != Some("InternalBattery") {
            continue;
        }
        let (current, max) = (dict_number(&desc, "Current Capacity")?, dict_number(&desc, "Max Capacity")?);
        if max <= 0.0 {
            return None;
        }
        return Some((current / max * 100.0).round().clamp(0.0, 100.0) as u8);
    }
    None
}

/// The whole power state. Reads only what a rule needs, so a rule that is off costs nothing.
pub fn read(want_thermal: bool, want_battery: bool, want_low_power: bool) -> PowerState {
    let (on_battery, battery_percent) = if want_battery { battery() } else { (None, None) };
    PowerState {
        thermal_level: if want_thermal { thermal_level() } else { None },
        on_battery,
        battery_percent,
        low_power_mode: if want_low_power { low_power_mode() } else { None },
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn probes_return_sane_values_on_this_mac() {
        let level = thermal_level().expect("thermal pressure level is readable");
        assert!(level <= 4, "level {level}");
        assert!(low_power_mode().is_some(), "Low Power Mode key is readable");
        let (on_battery, percent) = battery();
        assert!(on_battery.is_some(), "power source is readable");
        if let Some(p) = percent {
            assert!(p <= 100, "percent {p}");
        }
        let all = read(true, true, true);
        assert!(all.thermal_level.is_some());
        let none = read(false, false, false);
        assert_eq!(none, PowerState::default());
    }
}
