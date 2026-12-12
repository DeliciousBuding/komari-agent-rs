//! Linux network metrics from `/proc/net/dev`.
//!
//! Parses cumulative RX/TX byte counters, filters loopback and virtual
//! interfaces, applies user-configured NIC include/exclude glob patterns,
//! and computes per-second upload/download speeds via delta from the
//! previous monitoring tick.

use super::{NetInfo, PrevNetSnapshot};
use std::fs::File;
use std::io::{BufRead, BufReader};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Instant, SystemTime};

use crate::arena::{MAX_NETWORKS, SmallVec};
use crate::config::Config;

/// Warn about a zero-interface snapshot only once per process so a
/// misconfigured `include_nics`/`exclude_nics` (or an unexpected
/// `/proc/net/dev` read failure) surfaces prominently in the journal without
/// spamming it every monitoring tick.
static NET_EMPTY_WARNED: AtomicBool = AtomicBool::new(false);

// ── Parsing helpers ───────────────────────────────────────────────────────────

/// Split a `/proc/net/dev` line into interface name and the remainder after ':'.
fn parse_iface(line: &str) -> Option<(&str, &str)> {
    let line = line.trim_start();
    let colon = line.find(':')?;
    let name = line[..colon].trim();
    if name.is_empty() {
        None
    } else {
        Some((name, &line[colon + 1..]))
    }
}

/// Parse the 16 space-separated u64 stat fields after the interface name.
///
/// Column order (from kernel `net/core/net-procfs.c`):
///   rx: bytes, packets, errs, drop, fifo, frame, compressed, multicast
///   tx: bytes, packets, errs, drop, fifo, colls, carrier, compressed
fn parse_stats(rest: &str) -> Option<[u64; 16]> {
    let mut n = [0u64; 16];
    let mut it = rest.split_whitespace();
    for v in n.iter_mut() {
        *v = it.next()?.parse().ok()?;
    }
    Some(n)
}

use super::include_nic;

// ── Public entry point ────────────────────────────────────────────────────────

/// Collect network statistics for all eligible interfaces.
///
/// Reads `/proc/net/dev`, skips the two header lines, and for each remaining
/// line parses the interface name and 16 stat columns. Shared upstream NIC
/// selection applies hard exclusions, then include-first filepath patterns.
///
/// Speeds are computed as the delta from the previous call divided by elapsed
/// time.  On the first call all speeds are 0.
pub fn collect(config: &Config, prev: &mut PrevNetSnapshot) -> SmallVec<NetInfo, MAX_NETWORKS> {
    let now = Instant::now();
    let file = match File::open("/proc/net/dev") {
        Ok(f) => f,
        Err(err) => {
            if !NET_EMPTY_WARNED.swap(true, Ordering::Relaxed) {
                eprintln!(
                    "[komari] WARN: failed to open /proc/net/dev: {err} — net metrics will be zeros"
                );
            }
            return SmallVec::new();
        }
    };
    collect_reader(BufReader::new(file), config, prev, now, SystemTime::now)
}

fn collect_reader(
    reader: impl BufRead,
    config: &Config,
    prev: &mut PrevNetSnapshot,
    now: Instant,
    wall_time: impl FnOnce() -> SystemTime,
) -> SmallVec<NetInfo, MAX_NETWORKS> {
    let mut out = SmallVec::new();

    // Include the rejected count in the empty-selection diagnostic, including
    // upstream hard exclusions as well as user patterns.
    let mut filtered_interfaces = 0usize;

    for line in reader.lines().skip(2) {
        let line = match line {
            Ok(l) => l,
            Err(_) => continue,
        };
        let (name, rest) = match parse_iface(&line) {
            Some(v) => v,
            None => continue,
        };
        if !include_nic(name, config) {
            filtered_interfaces += 1;
            continue;
        }
        let nums = match parse_stats(rest) {
            Some(v) => v,
            None => continue,
        };
        let rx = nums[0]; // bytes received
        let tx = nums[8]; // bytes sent

        if out.push(NetInfo::new(name, tx, rx)).is_err() {
            break;
        }
    }
    prev.update(out.as_mut_slice(), now, wall_time());

    if out.is_empty() && !NET_EMPTY_WARNED.swap(true, Ordering::Relaxed) {
        eprintln!(
            "[komari] WARN: no eligible network interface after filtering \
             (include_nics={:?}, exclude_nics={:?}, interfaces filtered={}) — net metrics \
             will be zeros; verify against `ip -s link`",
            config.include_nics, config.exclude_nics, filtered_interfaces
        );
    }

    out
}

#[cfg(test)]
pub(crate) struct ReplaySnapshot(String);

#[cfg(test)]
impl ReplaySnapshot {
    pub(crate) fn new(counters: &[(u8, u64, u64)]) -> Self {
        use std::fmt::Write;
        let mut proc = String::from("Inter-| Receive | Transmit\n face | bytes   | bytes\n");
        for &(id, tx, rx) in counters {
            writeln!(&mut proc, " eth{id}: {rx} 0 0 0 0 0 0 0 {tx} 0 0 0 0 0 0 0").unwrap();
        }
        Self(proc)
    }

    pub(crate) fn collect(
        &self,
        config: &Config,
        prev: &mut PrevNetSnapshot,
        now: Instant,
        wall: SystemTime,
    ) -> SmallVec<NetInfo, MAX_NETWORKS> {
        collect_reader(self.0.as_bytes(), config, prev, now, || wall)
    }
}
