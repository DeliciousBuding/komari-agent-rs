#![allow(dead_code)]
// komari-agent-rs: macOS network metrics — getifaddrs AF_LINK + delta.
#![cfg(target_os = "macos")]

use std::ffi::CStr;
use std::time::Instant;

use crate::arena::{MAX_NETWORKS, SmallVec};
use crate::config::Config;

/// Per-interface network statistics for a single monitoring tick.
pub struct NetInfo {
    name_buf: [u8; 16],
    name_len: u8,
    pub up: u64,
    pub down: u64,
    pub total_up: u64,
    pub total_down: u64,
}

impl NetInfo {
    #[inline]
    pub fn name(&self) -> &str {
        std::str::from_utf8(&self.name_buf[..self.name_len as usize]).unwrap_or("?")
    }
}

// ── Previous snapshot ────────────────────────────────────────────────────────

pub struct PrevNetSnapshot {
    names: [[u8; 16]; MAX_NETWORKS],
    name_lens: [u8; MAX_NETWORKS],
    rx: [u64; MAX_NETWORKS],
    tx: [u64; MAX_NETWORKS],
    ts: Instant,
    len: u8,
}

impl PrevNetSnapshot {
    pub fn new() -> Self {
        Self {
            names: [[0u8; 16]; MAX_NETWORKS],
            name_lens: [0u8; MAX_NETWORKS],
            rx: [0u64; MAX_NETWORKS],
            tx: [0u64; MAX_NETWORKS],
            ts: Instant::now(),
            len: 0,
        }
    }

    fn get(&self, name: &str) -> Option<(u64, u64, Instant)> {
        let b = name.as_bytes();
        for i in 0..self.len as usize {
            if self.name_lens[i] as usize == b.len() && self.names[i][..b.len()] == *b {
                return Some((self.rx[i], self.tx[i], self.ts));
            }
        }
        None
    }
}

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

    let mut nn = [[0u8; 16]; MAX_NETWORKS];
    let mut nl = [0u8; MAX_NETWORKS];
    let mut nr = [0u64; MAX_NETWORKS];
    let mut nt = [0u64; MAX_NETWORKS];
    let mut nc: u8 = 0;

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

        // Compute per-second speeds from previous snapshot (saturating on counter reset).
        let (up, down) = match prev.get(name) {
            Some((prx, ptx, pts)) => {
                let secs = now.duration_since(pts).as_secs_f64();
                if secs < 0.001 {
                    (0, 0)
                } else {
                    (
                        (tx.saturating_sub(ptx) as f64 / secs) as u64,
                        (rx.saturating_sub(prx) as f64 / secs) as u64,
                    )
                }
            }
            None => (0, 0),
        };

        // Copy interface name into inline storage
        let b = name.as_bytes();
        let n = b.len().min(15);
        let mut name_buf = [0u8; 16];
        name_buf[..n].copy_from_slice(&b[..n]);

        let _ = out.push(NetInfo {
            name_buf,
            name_len: n as u8,
            up,
            down,
            total_up: tx,
            total_down: rx,
        });

        if (nc as usize) < MAX_NETWORKS {
            nn[nc as usize][..n].copy_from_slice(&b[..n]);
            nl[nc as usize] = n as u8;
            nr[nc as usize] = rx;
            nt[nc as usize] = tx;
            nc += 1;
        }

        cur = ifa.ifa_next;
    }

    unsafe { freeifaddrs(ifa_head) };

    // Commit the new snapshot for the next call
    prev.names = nn;
    prev.name_lens = nl;
    prev.rx = nr;
    prev.tx = nt;
    prev.ts = now;
    prev.len = nc;

    out
}
