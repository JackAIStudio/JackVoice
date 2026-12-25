//! Read aggregate counters only. No subprocesses, app list or connectivity probes.
use super::Sample;
use core_foundation::{
    base::{CFType, CFTypeRef, TCFType},
    dictionary::{CFDictionary, CFMutableDictionaryRef},
    number::CFNumber,
    string::{CFString, CFStringRef},
};
use std::{
    ffi::{c_char, c_void},
    ptr,
    sync::OnceLock,
};

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOServiceMatching(name: *const c_char) -> CFMutableDictionaryRef;
    fn IOServiceGetMatchingService(port: u32, matching: CFMutableDictionaryRef) -> u32;
    fn IORegistryEntryCreateCFProperty(
        entry: u32,
        key: CFStringRef,
        allocator: *const c_void,
        options: u32,
    ) -> CFTypeRef;
    fn IOObjectRelease(entry: u32) -> i32;
}

fn gpu_percent() -> Option<u8> {
    let key = CFString::new("PerformanceStatistics");
    // IOServiceGetMatchingService consumes its dictionary. The returned service
    // and property each have one owned reference, even if a downcast fails.
    let raw = unsafe {
        let matching = IOServiceMatching(c"IOAccelerator".as_ptr());
        if matching.is_null() {
            return None;
        }
        let service = IOServiceGetMatchingService(0, matching);
        if service == 0 {
            return None;
        }
        let property =
            IORegistryEntryCreateCFProperty(service, key.as_concrete_TypeRef(), ptr::null(), 0);
        IOObjectRelease(service);
        property
    };
    if raw.is_null() {
        return None;
    }
    let stats = unsafe { CFType::wrap_under_create_rule(raw) }.downcast_into::<CFDictionary>()?;
    let utilization = CFString::new("Device Utilization %");
    let value = stats.find(utilization.as_CFTypeRef())?;
    let number = unsafe { CFType::wrap_under_get_rule(*value) }.downcast_into::<CFNumber>()?;
    u8::try_from(number.to_i64()?).ok().filter(|v| *v <= 100)
}

fn memory_pressure() -> Option<bool> {
    let mut level = 0i32;
    let mut len = std::mem::size_of_val(&level);
    let rc = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            ptr::addr_of_mut!(level).cast(),
            &mut len,
            ptr::null_mut(),
            0,
        )
    };
    if rc != 0 || len != std::mem::size_of_val(&level) {
        return None;
    }
    match level {
        1 => Some(false),
        2 | 4 => Some(true),
        _ => None,
    }
}

fn cpu_ticks() -> Option<[u32; 4]> {
    // mach_host_self gives us a send right. Reuse one for the process lifetime.
    static HOST: OnceLock<libc::mach_port_t> = OnceLock::new();
    #[allow(deprecated)]
    let host = *HOST.get_or_init(|| unsafe { libc::mach_host_self() });
    let mut info = libc::host_cpu_load_info { cpu_ticks: [0; 4] };
    let mut n = libc::HOST_CPU_LOAD_INFO_COUNT;
    let rc = unsafe {
        libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            ptr::addr_of_mut!(info).cast(),
            &mut n,
        )
    };
    (rc == 0 && n == libc::HOST_CPU_LOAD_INFO_COUNT).then_some(info.cpu_ticks)
}

fn cpu_percent(before: [u32; 4], after: [u32; 4]) -> Option<u8> {
    let delta: [u64; 4] = std::array::from_fn(|i| u64::from(after[i].wrapping_sub(before[i])));
    let total: u64 = delta.iter().sum();
    let busy = total - delta[libc::CPU_STATE_IDLE as usize];
    (total != 0).then(|| (100 * busy / total) as u8)
}

pub(super) fn sample_load(previous: Option<[u32; 4]>) -> (Sample, Option<[u32; 4]>) {
    let ticks = cpu_ticks();
    let cpu = previous.zip(ticks).and_then(|(a, b)| cpu_percent(a, b));
    (
        Sample {
            cpu,
            gpu: gpu_percent(),
            pressure: memory_pressure().unwrap_or(false),
        },
        ticks,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn aggregate_cpu_handles_wraparound_and_zero_ticks() {
        assert_eq!(cpu_percent([0; 4], [0; 4]), None);
        assert_eq!(cpu_percent([0; 4], [60, 20, 10, 10]), Some(90));
        assert_eq!(cpu_percent([u32::MAX, 0, 0, 0], [1, 0, 8, 0]), Some(20));
    }

    #[test]
    #[ignore = "local verification of native Apple Silicon resource counters"]
    fn live_metrics() {
        let mut last = None;
        for i in 0..4 {
            let (sample, ticks) = sample_load(last);
            println!("native sample {i}: {sample:?}");
            assert!(sample.gpu.is_some_and(|pct| pct <= 100));
            if i > 0 {
                assert!(sample.cpu.is_some_and(|pct| pct <= 100));
            }
            assert!(memory_pressure().is_some());
            last = ticks;
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }
}
