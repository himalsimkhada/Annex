//! Small system helpers: clocks, machine name, permissions.

use std::ffi::{CStr, c_char, c_int, c_void};
use std::time::{Duration, Instant};

use objc2_core_foundation::CFString;
use objc2_core_graphics::{CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};

#[repr(C)]
struct MachTimebase {
    numer: u32,
    denom: u32,
}

unsafe extern "C" {
    fn mach_absolute_time() -> u64;
    fn mach_timebase_info(info: *mut MachTimebase) -> c_int;
    fn sysctlbyname(name: *const c_char, oldp: *mut c_void, oldlenp: *mut usize, newp: *mut c_void, newlen: usize) -> c_int;
}

#[link(name = "SystemConfiguration", kind = "framework")]
unsafe extern "C" {
    fn SCDynamicStoreCopyComputerName(store: *const c_void, encoding: *mut u32) -> *const CFString;
}

/// Converts a mach absolute time (e.g. SCK's `displayTime`) to an `Instant`.
pub fn instant_from_mach(t: u64) -> Instant {
    let mut tb = MachTimebase { numer: 0, denom: 0 };
    let now_mach = unsafe {
        mach_timebase_info(&mut tb);
        mach_absolute_time()
    };
    let now = Instant::now();
    if tb.denom == 0 || t > now_mach {
        return now;
    }
    let ns = (now_mach - t) as u128 * tb.numer as u128 / tb.denom as u128;
    now.checked_sub(Duration::from_nanos(ns as u64)).unwrap_or(now)
}

fn sysctl_string(name: &CStr) -> Option<String> {
    let mut len = 0usize;
    unsafe {
        if sysctlbyname(name.as_ptr(), std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0) != 0 || len == 0 {
            return None;
        }
        let mut buf = vec![0u8; len];
        if sysctlbyname(name.as_ptr(), buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0) != 0 {
            return None;
        }
        CStr::from_bytes_until_nul(&buf).ok().map(|s| s.to_string_lossy().into_owned())
    }
}

/// Chip name, e.g. "Apple M1 Pro". Used for the encoder budget.
pub fn machine_name() -> String {
    sysctl_string(c"machdep.cpu.brand_string").unwrap_or_else(|| "Apple silicon".into())
}

/// The user-visible computer name ("Alex's MacBook Air" style).
pub fn computer_name() -> Option<String> {
    unsafe {
        let s = SCDynamicStoreCopyComputerName(std::ptr::null(), std::ptr::null_mut());
        if s.is_null() {
            return None;
        }
        let owned = objc2_core_foundation::CFRetained::from_raw(std::ptr::NonNull::new_unchecked(s as *mut CFString));
        Some(owned.to_string())
    }
}

pub fn has_screen_recording() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Shows the system prompt (once); returns whether access is granted now.
pub fn request_screen_recording() -> bool {
    CGRequestScreenCaptureAccess()
}

/// Wraps a value so it can cross into Apple callbacks that run on other
/// threads. Only used for CoreFoundation/ObjC objects documented as safe to
/// hand between threads (pixel buffers, sample buffers, sessions).
pub struct SendBox<T>(pub T);
unsafe impl<T> Send for SendBox<T> {}
unsafe impl<T> Sync for SendBox<T> {}

/// macOS reports serious or critical heat (it is throttling, or about to).
pub fn thermal_serious() -> bool {
    use objc2_foundation::{NSProcessInfo, NSProcessInfoThermalState};
    let state = NSProcessInfo::processInfo().thermalState();
    state == NSProcessInfoThermalState::Serious || state == NSProcessInfoThermalState::Critical
}

#[link(name = "IOKit", kind = "framework")]
unsafe extern "C" {
    fn IOServiceMatching(name: *const c_char) -> *mut c_void;
    fn IOServiceGetMatchingServices(main_port: u32, matching: *mut c_void, existing: *mut u32) -> i32;
    fn IOIteratorNext(iterator: u32) -> u32;
    fn IOObjectRelease(object: u32) -> i32;
    fn IORegistryEntryCreateCFProperty(entry: u32, key: &CFString, allocator: *const c_void, options: u32) -> *mut c_void;
    fn IOPSCopyPowerSourcesInfo() -> *mut c_void;
    fn IOPSGetProvidingPowerSourceType(snapshot: *const c_void) -> *const CFString;
}

/// How busy the GPU is, in percent ("Device Utilization %" of the GPU's
/// IOAccelerator, the number Activity Monitor's GPU history shows). The
/// highest one if there are several. `None` when macOS doesn't say.
pub fn gpu_busy_percent() -> Option<u8> {
    use objc2_core_foundation::{CFDictionary, CFNumber, CFNumberType, CFRetained};
    use std::ptr::NonNull;
    unsafe {
        let matching = IOServiceMatching(c"IOAccelerator".as_ptr());
        if matching.is_null() {
            return None;
        }
        let mut iter = 0u32;
        // Takes ownership of `matching`.
        if IOServiceGetMatchingServices(0, matching, &mut iter) != 0 {
            return None;
        }
        let stats_key = CFString::from_static_str("PerformanceStatistics");
        let busy_key = CFString::from_static_str("Device Utilization %");
        let mut best: Option<i64> = None;
        loop {
            let entry = IOIteratorNext(iter);
            if entry == 0 {
                break;
            }
            let stats = IORegistryEntryCreateCFProperty(entry, &stats_key, std::ptr::null(), 0);
            IOObjectRelease(entry);
            let Some(stats) = NonNull::new(stats as *mut CFDictionary) else { continue };
            let stats: CFRetained<CFDictionary> = CFRetained::from_raw(stats);
            let v = stats.value(&*busy_key as *const CFString as *const c_void) as *const CFNumber;
            if let Some(n) = v.as_ref() {
                let mut out: i64 = 0;
                if n.value(CFNumberType::SInt64Type, &mut out as *mut i64 as *mut c_void) {
                    best = Some(best.map_or(out, |b| b.max(out)));
                }
            }
        }
        IOObjectRelease(iter);
        best.map(|v| v.clamp(0, 100) as u8)
    }
}

/// Running on battery, or with Low Power Mode on: Annex saves power.
pub fn power_saving() -> bool {
    use objc2_core_foundation::CFRetained;
    use std::ptr::NonNull;
    if objc2_foundation::NSProcessInfo::processInfo().isLowPowerModeEnabled() {
        return true;
    }
    unsafe {
        let Some(info) = NonNull::new(IOPSCopyPowerSourcesInfo()) else { return false };
        let info: CFRetained<objc2_core_foundation::CFType> = CFRetained::from_raw(info.cast());
        let kind = IOPSGetProvidingPowerSourceType(&*info as *const _ as *const c_void);
        kind.as_ref().is_some_and(|k| k.to_string() == "Battery Power")
    }
}

#[cfg(test)]
mod power_tests {
    #[test]
    fn reads_gpu_and_power() {
        // On a Mac these answer; the values themselves vary.
        let gpu = super::gpu_busy_percent();
        assert!(gpu.is_some(), "no GPU utilisation from IOKit");
        println!("gpu busy {:?} %, power saving {}", gpu, super::power_saving());
    }
}
