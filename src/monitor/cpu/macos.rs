#![allow(dead_code)]
// komari-agent-rs: macOS CPU metrics — host_processor_info + sysctlbyname FFI.
#![cfg(target_os = "macos")]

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

// ── Mach FFI (libSystem) ─────────────────────────────────────────────────────

type MachPort = u32;
type NaturalT = u32;
type IntegerT = i32;
type MachMsgTypeNumberT = NaturalT;
type KernReturnT = i32;
type VmSizeT = u64;

const PROCESSOR_CPU_LOAD_INFO: i32 = 2;
const CPU_STATE_MAX: usize = 4;

unsafe extern "C" {
    fn mach_host_self() -> MachPort;
    static mach_task_self_: MachPort;
    fn host_processor_info(
        host: MachPort,
        flavor: i32,
        out_processor_count: *mut NaturalT,
        out_processor_info: *mut *mut IntegerT,
        out_processor_infoCnt: *mut MachMsgTypeNumberT,
    ) -> KernReturnT;
    fn vm_deallocate(target: MachPort, address: usize, size: VmSizeT) -> KernReturnT;
}

// ── sysctl FFI (libSystem) ──────────────────────────────────────────────────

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

unsafe fn sysctl_u64(name: &CStr) -> Option<u64> {
    let mut val: u64 = 0;
    let mut len = std::mem::size_of::<u64>();
    let ret = unsafe {
        sysctlbyname(
            name.as_ptr().cast(),
            (&mut val) as *mut u64 as *mut u8,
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
    // ── CPU usage via host_processor_info (Mach) ──
    let host = unsafe { mach_host_self() };

    let mut cpu_count: NaturalT = 0;
    let mut cpu_info: *mut IntegerT = std::ptr::null_mut();
    let mut info_count: MachMsgTypeNumberT = 0;

    let kr = unsafe {
        host_processor_info(
            host,
            PROCESSOR_CPU_LOAD_INFO,
            &mut cpu_count,
            &mut cpu_info,
            &mut info_count,
        )
    };

    let usage = if kr == 0 && !cpu_info.is_null() && cpu_count > 0 {
        // cpu_info layout per processor: [CPU_STATE_USER, CPU_STATE_SYSTEM,
        // CPU_STATE_IDLE, CPU_STATE_NICE]
        let slots = (cpu_count as usize)
            .saturating_mul(CPU_STATE_MAX)
            .min(info_count as usize);
        let slice = unsafe { std::slice::from_raw_parts(cpu_info, slots) };

        let mut total_ticks: u64 = 0;
        let mut idle_ticks: u64 = 0;
        for chunk in slice.as_chunks::<CPU_STATE_MAX>().0 {
            // USER + SYSTEM + IDLE + NICE
            let user = chunk[0] as u32 as u64;
            let sys = chunk[1] as u32 as u64;
            let idle = chunk[2] as u32 as u64;
            let nice = chunk[3] as u32 as u64;
            total_ticks = total_ticks
                .saturating_add(user)
                .saturating_add(sys)
                .saturating_add(idle)
                .saturating_add(nice);
            idle_ticks = idle_ticks.saturating_add(idle);
        }

        let u = prev.observe(total_ticks, idle_ticks);

        // Free the processor info array from the current task's address space.
        let dealloc_kr = unsafe {
            vm_deallocate(
                mach_task_self_,
                cpu_info as usize,
                (info_count as u64).saturating_mul(std::mem::size_of::<IntegerT>() as u64),
            )
        };
        debug_assert_eq!(dealloc_kr, 0);

        u
    } else {
        // Even on error, release any Mach-allocated buffer using the task port.
        if !cpu_info.is_null() && info_count > 0 {
            let dealloc_kr = unsafe {
                vm_deallocate(
                    mach_task_self_,
                    cpu_info as usize,
                    (info_count as u64).saturating_mul(std::mem::size_of::<IntegerT>() as u64),
                )
            };
            debug_assert_eq!(dealloc_kr, 0);
        }
        0.0
    };

    Ok(usage)
}

pub fn collect_identity(arena: &mut ScratchArena) -> Result<CpuIdentity<'_>, MetricErr> {
    // ── CPU name via sysctl ──
    let mut name_buf = [0u8; 256];
    let cpu_name =
        unsafe { sysctl_str(c"machdep.cpu.brand_string", &mut name_buf) }.unwrap_or("Unknown");

    // ── Core counts via sysctl ──
    let physical_cores = unsafe { sysctl_u32(c"hw.physicalcpu") }.unwrap_or(1);
    let logical_cores = unsafe { sysctl_u32(c"hw.logicalcpu") }.unwrap_or(physical_cores);

    Ok(CpuIdentity {
        name: arena.alloc_str(cpu_name),
        cores: logical_cores,
        physical_cores,
        arch: std::env::consts::ARCH,
    })
}
