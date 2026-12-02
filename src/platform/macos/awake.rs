//! Keep the Mac awake while a job runs: one IOKit power assertion per job.
//!
//! The assertion is `PreventUserIdleSystemSleep`: the system does not idle-sleep, the display
//! may still sleep. It is held from the moment the job is admitted until the guard is dropped.
//! The kernel also drops the assertions of a process that dies, so a killed rigsem cannot leave
//! one behind.

use anyhow::{Result, bail};
use std::ffi::{CString, c_char, c_void};

type CFTypeRef = *const c_void;

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
/// `kIOPMAssertionLevelOn`.
const ASSERTION_LEVEL_ON: u32 = 255;
/// `kIOPMAssertionTypePreventUserIdleSystemSleep`.
const ASSERTION_TYPE: &str = "PreventUserIdleSystemSleep";

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOPMAssertionCreateWithName(assertion_type: CFTypeRef, level: u32, name: CFTypeRef, assertion_id: *mut u32) -> i32;
    fn IOPMAssertionRelease(assertion_id: u32) -> i32;
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFStringCreateWithCString(alloc: CFTypeRef, c_str: *const c_char, encoding: u32) -> CFTypeRef;
    fn CFRelease(cf: CFTypeRef);
}

/// A held power assertion. Dropping it releases the assertion.
#[derive(Debug)]
pub struct KeepAwake {
    id: u32,
}

/// A CoreFoundation string that is released on drop.
struct CfString(CFTypeRef);

impl CfString {
    fn new(text: &str) -> Result<CfString> {
        let c = CString::new(text.replace('\0', " "))?;
        // SAFETY: `c` is NUL-terminated; a null allocator means the default one.
        let s = unsafe { CFStringCreateWithCString(std::ptr::null(), c.as_ptr(), K_CF_STRING_ENCODING_UTF8) };
        if s.is_null() {
            bail!("CFStringCreateWithCString failed");
        }
        Ok(CfString(s))
    }
}

impl Drop for CfString {
    fn drop(&mut self) {
        // SAFETY: created by CFStringCreateWithCString and released once.
        unsafe { CFRelease(self.0) };
    }
}

impl KeepAwake {
    /// Hold the assertion; `pmset -g assertions` lists it as `rigsem: <reason>`.
    pub fn acquire(reason: &str) -> Result<KeepAwake> {
        let kind = CfString::new(ASSERTION_TYPE)?;
        let name = CfString::new(&format!("rigsem: {reason}"))?;
        let mut id = 0u32;
        // SAFETY: both strings are valid CFStrings for the call; `id` is a valid out pointer.
        let rc = unsafe { IOPMAssertionCreateWithName(kind.0, ASSERTION_LEVEL_ON, name.0, &mut id) };
        if rc != 0 {
            bail!("IOPMAssertionCreateWithName returned {rc:#x}");
        }
        Ok(KeepAwake { id })
    }

    /// Release the assertion now (dropping the guard does the same).
    pub fn release(self) {
        drop(self);
    }
}

impl Drop for KeepAwake {
    fn drop(&mut self) {
        // SAFETY: the id came from a successful create; a failed release is not actionable.
        unsafe { IOPMAssertionRelease(self.id) };
    }
}
