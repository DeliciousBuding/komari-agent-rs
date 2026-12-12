#![allow(dead_code)]
// komari-agent-rs: macOS network metrics — getifaddrs AF_LINK + delta.
#![cfg(target_os = "macos")]

use super::{NetInfo, PrevNetSnapshot};
use std::ffi::CStr;
use std::time::{Instant, SystemTime};

use crate::arena::{MAX_NETWORKS, SmallVec};
use crate::config::Config;

// ── FFI: getifaddrs / freeifaddrs (libSystem) ────────────────────────────────

const AF_LINK: u16 = 18;

#[repr(C)]
struct SockAddrDl {
    sdl_len: u8,        // offset 0
    sdl_family: u8,     // offset 1
    sdl_index: u16,     // offset 2
    sdl_type: u8,       // offset 4
    sdl_nlen: u8,       // offset 5
    sdl_alen: u8,       // offset 6
    sdl_slen: u8,       // offset 7
    sdl_data: [u8; 12], // offset 8
}

// struct if_data — Darwin layout returned by getifaddrs() for AF_LINK
// (see Darwin <net/if_var.h> and libc::if_data; counters are u32, NOT u64).
#[repr(C)]
struct IfData {
    ifi_type: u8,        // offset 0
    ifi_typelen: u8,     // offset 1
    ifi_physical: u8,    // offset 2
    ifi_addrlen: u8,     // offset 3
    ifi_hdrlen: u8,      // offset 4
    ifi_recvquota: u8,   // offset 5
    ifi_xmitquota: u8,   // offset 6
    ifi_unused1: u8,     // offset 7
    ifi_mtu: u32,        // offset 8
    ifi_metric: u32,     // offset 12
    ifi_baudrate: u32,   // offset 16
    ifi_ipackets: u32,   // offset 20
    ifi_ierrors: u32,    // offset 24
    ifi_opackets: u32,   // offset 28
    ifi_oerrors: u32,    // offset 32
    ifi_collisions: u32, // offset 36
    ifi_ibytes: u32,     // offset 40
    ifi_obytes: u32,     // offset 44
    ifi_imcasts: u32,    // offset 48
    ifi_omcasts: u32,    // offset 52
    ifi_iqdrops: u32,    // offset 56
    ifi_noproto: u32,    // offset 60
                         // remaining fields (recvtiming, xmittiming, lastchange) not needed
}

const _: () = assert!(std::mem::offset_of!(IfData, ifi_ibytes) == 40);
const _: () = assert!(std::mem::offset_of!(IfData, ifi_obytes) == 44);

use crate::monitor::ip::macos::IfAddrs;
use crate::monitor::ip::macos::{freeifaddrs, getifaddrs};

// ── Interface filtering ─────────────────────────────────────────────────────

use super::include_nic;

// ── collect ─────────────────────────────────────────────────────────────────

/// Collect network statistics for all eligible interfaces via `getifaddrs`.
///
/// Iterates AF_LINK entries to read `ifi_ibytes` / `ifi_obytes` cumulative
/// counters, including inactive interfaces' cumulative traffic like Go netstat.
/// Applies the shared upstream NIC-name selection rules.
/// Computes per-second upload/download speeds via delta from the previous tick.
pub fn collect(config: &Config, prev: &mut PrevNetSnapshot) -> SmallVec<NetInfo, MAX_NETWORKS> {
    let mut out = SmallVec::new();
    let now = Instant::now();

    let mut ifa_head: *mut IfAddrs = std::ptr::null_mut();
    let ret = unsafe { getifaddrs(&mut ifa_head) };
    if ret != 0 {
        return out;
    }

    let mut cur = ifa_head;
    while !cur.is_null() {
        let ifa = unsafe { &*cur };

        // Get interface name
        if ifa.ifa_name.is_null() {
            cur = ifa.ifa_next;
            continue;
        }
        let name = match unsafe { CStr::from_ptr(ifa.ifa_name) }.to_str() {
            Ok(s) => s,
            Err(_) => {
                cur = ifa.ifa_next;
                continue;
            }
        };

        if !include_nic(name, config) {
            cur = ifa.ifa_next;
            continue;
        }

        // Only AF_LINK entries carry if_data with byte counters.
        // Darwin sockaddr layout is `[u8 sa_len, u8 sa_family, ...]`; reading
        // `sa_family` as u16 from offset 0 mixes `sa_len` into the value.
        if ifa.ifa_addr.is_null() {
            cur = ifa.ifa_next;
            continue;
        }
        let family = unsafe { *(ifa.ifa_addr as *const u8).add(1) } as u16;
        if family != AF_LINK {
            cur = ifa.ifa_next;
            continue;
        }

        // Read if_data counters
        if ifa.ifa_data.is_null() {
            cur = ifa.ifa_next;
            continue;
        }
        let ifd = unsafe { &*(ifa.ifa_data as *const IfData) };
        let rx = ifd.ifi_ibytes as u64;
        let tx = ifd.ifi_obytes as u64;

        if out.push(NetInfo::new(name, tx, rx)).is_err() {
            break;
        }
        cur = ifa.ifa_next;
    }

    unsafe { freeifaddrs(ifa_head) };

    prev.update(out.as_mut_slice(), now, SystemTime::now());
    out
}
