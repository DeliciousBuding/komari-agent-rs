// komari-agent-rs: FreeBSD CPU metrics — sysctlbyname kern.cp_times + hw.model + hw.ncpu.
#![cfg(target_os = "freebsd")]
#![allow(dead_code)]

use super::{CpuIdentity, PrevCpu};
use crate::arena::ScratchArena;
use std::{ffi::CStr, io};

#[derive(Debug)]
pub enum MetricErr {
    Io(io::Error),
    Parse(String),
}
impl From<io::Error> for MetricErr {
    fn from(e: io::Error) -> Self {
        MetricErr::Io(e)
    }
}

// ── sysctl FFI (libc) ──────────────────────────────────────────────────────

// FreeBSD CPUSTATES = 5: CP_USER=0, CP_NICE=1, CP_SYS=2, CP_INTR=3, CP_IDLE=4
const CPUSTATES: usize = 5;

unsafe extern "C" {
    fn sysctlbyname(
        name: *const u8,
        oldp: *mut u8,
        oldlenp: *mut usize,
        newp: *const u8,
        newlen: usize,
    ) -> i32;
}

// ── Helpers ─────────────────────────────────────────────────────────────────

unsafe fn sysctl_str<'a>(name: &CStr, buf: &'a mut [u8]) -> Option<&'a str> {
    let mut len = buf.len();
    let ret = unsafe {
        sysctlbyname(
            name.as_ptr().cast(),
            buf.as_mut_ptr(),
            &mut len,
            std::ptr::null(),
            0,
        )
    };
    if ret != 0 || len == 0 {
        return None;
    }
    let end = buf[..len.min(buf.len())]
        .iter()
        .position(|&b| b == 0)
        .unwrap_or(len);
    std::str::from_utf8(&buf[..end]).ok()
}

unsafe fn sysctl_u32(name: &CStr) -> Option<u32> {
    let mut val: u32 = 0;
    let mut len = std::mem::size_of::<u32>();
    let ret = unsafe {
        sysctlbyname(
            name.as_ptr().cast(),
            (&mut val) as *mut u32 as *mut u8,
            &mut len,
            std::ptr::null(),
            0,
        )
    };
    if ret == 0 { Some(val) } else { None }
}

// ── collect_cpu ─────────────────────────────────────────────────────────────

/// Sample aggregate CPU ticks without querying hardware identity.
pub fn sample_usage(prev: &mut PrevCpu) -> Result<f64, MetricErr> {
    // ── CPU usage via kern.cp_times ──
    let ncpu = unsafe { sysctl_u32(c"hw.ncpu") }.unwrap_or(1) as usize;
    let slots = ncpu * CPUSTATES; // 5 longs per CPU

    let mut len: usize = 0;
    // First call: get required buffer size
    let ret = unsafe {
        sysctlbyname(
            c"kern.cp_times".as_ptr().cast(),
            std::ptr::null_mut(),
            &mut len,
            std::ptr::null(),
            0,
        )
    };

    let mut usage = 0.0;

    if ret == 0 && len >= slots * std::mem::size_of::<u64>() {
        let mut buf: Vec<u64> = vec![0u64; slots];
        len = slots * std::mem::size_of::<u64>();
        let ret2 = unsafe {
            sysctlbyname(
                c"kern.cp_times".as_ptr().cast(),
                buf.as_mut_ptr() as *mut u8,
                &mut len,
                std::ptr::null(),
                0,
            )
        };

        if ret2 == 0 {
            let mut total_ticks: u64 = 0;
            let mut idle_ticks: u64 = 0;

            for i in 0..ncpu {
                let base = i * CPUSTATES;
                // CP_USER(0) + CP_NICE(1) + CP_SYS(2) + CP_INTR(3) + CP_IDLE(4)
                total_ticks +=
                    buf[base] + buf[base + 1] + buf[base + 2] + buf[base + 3] + buf[base + 4];
                idle_ticks += buf[base + 4]; // CP_IDLE
            }

            usage = prev.observe(total_ticks, idle_ticks);
        }
    }

    Ok(usage)
}

pub fn collect_identity(arena: &mut ScratchArena) -> Result<CpuIdentity<'_>, MetricErr> {
    // ── CPU name via hw.model ──
    let mut name_buf = [0u8; 256];
    let cpu_name = unsafe { sysctl_str(c"hw.model", &mut name_buf) }.unwrap_or("Unknown");

    // ── Core counts: hw.ncpu = logical cores ──
    let logical_cores = unsafe { sysctl_u32(c"hw.ncpu") }.unwrap_or(1);

    // FreeBSD doesn't expose hw.physicalcpu — use logical_cores as fallback.
    let physical_cores = logical_cores;

    Ok(CpuIdentity {
        name: arena.alloc_str(cpu_name),
        cores: logical_cores,
        physical_cores,
        arch: std::env::consts::ARCH,
    })
}
