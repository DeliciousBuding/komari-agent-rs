// komari-agent-rs: FreeBSD network metrics — getifaddrs AF_LINK + delta.
#![cfg(target_os = "freebsd")]
#![allow(dead_code)]

use super::{NetInfo, PrevNetSnapshot};
use std::ffi::CStr;
use std::time::{Instant, SystemTime};

use crate::arena::{MAX_NETWORKS, SmallVec};
use crate::config::Config;

// ── FFI: getifaddrs / freeifaddrs (libc) ────────────────────────────────────

const AF_LINK: u16 = 18; // AF_LINK on FreeBSD

// struct if_data — 64-bit FreeBSD layout (from net/if_var.h)
#[repr(C)]
struct IfData {
    ifi_type: u8,        // offset 0
    ifi_physical: u8,    // offset 1
    ifi_addrlen: u8,     // offset 2
    ifi_hdrlen: u8,      // offset 3
    ifi_link_state: u8,  // offset 4
    ifi_vhid: u8,        // offset 5
    ifi_datalen: u16,    // offset 6
    ifi_mtu: u32,        // offset 8
    ifi_metric: u32,     // offset 12
    ifi_baudrate: u64,   // offset 16
    ifi_ipackets: u64,   // offset 24
    ifi_ierrors: u64,    // offset 32
    ifi_opackets: u64,   // offset 40
    ifi_oerrors: u64,    // offset 48
    ifi_collisions: u64, // offset 56
    ifi_ibytes: u64,     // offset 64
    ifi_obytes: u64,     // offset 72
    ifi_imcasts: u64,    // offset 80
    ifi_omcasts: u64,    // offset 88
    ifi_iqdrops: u64,    // offset 96
    ifi_oqdrops: u64,    // offset 104
    ifi_noproto: u64,    // offset 112
    ifi_hwassist: u64,   // offset 120
                         // __ifi_epoch and __ifi_lastchange follow (16 bytes each)
}

use crate::monitor::ip::freebsd::{IfAddrs, freeifaddrs, getifaddrs};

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

        // Only AF_LINK entries carry if_data with byte counters
        if ifa.ifa_addr.is_null() {
            cur = ifa.ifa_next;
            continue;
        }
        // FreeBSD/BSD sockaddr has sa_len at offset 0, sa_family at offset 1
        let family = unsafe { *(ifa.ifa_addr.add(1)) } as u16;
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
        let rx = ifd.ifi_ibytes;
        let tx = ifd.ifi_obytes;

        if out.push(NetInfo::new(name, tx, rx)).is_err() {
            break;
        }
        cur = ifa.ifa_next;
    }

    unsafe { freeifaddrs(ifa_head) };

    prev.update(out.as_mut_slice(), now, SystemTime::now());
    out
}
