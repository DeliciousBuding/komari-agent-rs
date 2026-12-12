// komari-agent-rs: Linux CPU metrics — /proc/stat delta + /proc/cpuinfo parsing.
#![allow(dead_code)]

use super::{CpuIdentity, PrevCpu};
use crate::arena::ScratchArena;
use std::fs;
use std::io::{self, Read};
use std::sync::OnceLock;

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

/// Sample the native aggregate counters; hardware identity is not needed.
pub fn sample_usage(prev: &mut PrevCpu) -> Result<f64, MetricErr> {
    // ── /proc/stat: aggregate CPU jiffies → delta usage % ──
    let (total, idle) = read_aggregate_ticks(fs::File::open("/proc/stat")?)?;

    Ok(prev.observe(total, idle))
}

pub fn collect_identity(_arena: &mut ScratchArena) -> Result<CpuIdentity<'_>, MetricErr> {
    // ── /proc/cpuinfo: name, logical cores, physical cores ──
    // Static for the process lifetime; reading + parsing it every tick is
    // expensive on many-core hosts. Only a successful read is cached.
    static STATIC_INFO: OnceLock<(String, u32, u32)> = OnceLock::new();
    let (name, cores, physical_cores) =
        cached_cpuinfo(&STATIC_INFO, || fs::read_to_string("/proc/cpuinfo"))?;
    Ok(CpuIdentity {
        name: name.as_str(),
        cores: *cores,
        physical_cores: *physical_cores,
        arch: std::env::consts::ARCH,
    })
}

fn cached_cpuinfo(
    cache: &OnceLock<(String, u32, u32)>,
    read: impl FnOnce() -> io::Result<String>,
) -> io::Result<&(String, u32, u32)> {
    if let Some(value) = cache.get() {
        return Ok(value);
    }
    let parsed = parse_cpuinfo(&read()?);
    Ok(cache.get_or_init(|| parsed))
}

// The kernel documents the first line as aggregate "cpu" counters.
// Cap the read so per-CPU and IRQ rows cannot increase userspace buffer size.
fn read_aggregate_ticks(mut reader: impl Read) -> Result<(u64, u64), MetricErr> {
    let mut buf = [0; 512];
    let mut filled = 0;
    while filled < buf.len() {
        let count = match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error.into()),
        };
        if let Some(end) = buf[filled..filled + count].iter().position(|&b| b == b'\n') {
            let cpu = std::str::from_utf8(&buf[..filled + end]).map_err(io::Error::other)?;
            return parse_stat(cpu);
        }
        filled += count;
    }

    Err(MetricErr::Parse(
        "truncated aggregate CPU line in /proc/stat".into(),
    ))
}

fn parse_stat(stat: &str) -> Result<(u64, u64), MetricErr> {
    let line = stat
        .lines()
        .find(|l| l.starts_with("cpu "))
        .ok_or_else(|| MetricErr::Parse("missing 'cpu' line in /proc/stat".into()))?;
    let mut nums = [0u64; 10];
    for (i, tok) in line.split_ascii_whitespace().skip(1).take(10).enumerate() {
        nums[i] = tok
            .parse()
            .map_err(|_| MetricErr::Parse(format!("bad cpu field: {tok}")))?;
    }
    // guest and guest_nice are already included in user/nice by Linux.
    let mut total: u64 = 0;
    for &n in &nums[..8] {
        total = total
            .checked_add(n)
            .ok_or_else(|| MetricErr::Parse("cpu jiffy sum overflow".into()))?;
    }
    let idle = nums[3]
        .checked_add(nums[4])
        .ok_or_else(|| MetricErr::Parse("cpu idle sum overflow".into()))?;
    Ok((total, idle)) // idle + iowait
}

fn parse_cpuinfo(data: &str) -> (String, u32, u32) {
    use std::collections::BTreeSet;
    let mut name = None;
    let mut processors = 0u32;
    let mut physical = BTreeSet::new();
    let mut arm_names = BTreeSet::new();
    for section in data.split("\n\n") {
        let (mut socket, mut core, mut implementer, mut part) = (None, None, None, None);
        for (key, value) in section.lines().filter_map(|l| l.split_once(':')) {
            let value = value.trim();
            match key.trim() {
                "model name" | "Hardware" | "Processor" if name.is_none() && !value.is_empty() => {
                    name = Some(value.to_string())
                }
                "processor" => processors += 1,
                "physical id" => socket = value.parse::<u32>().ok(),
                "core id" => core = value.parse::<u32>().ok(),
                "CPU implementer" => implementer = parse_hex(value),
                "CPU part" => part = parse_hex(value),
                _ => {}
            }
        }
        if let (Some(socket), Some(core)) = (socket, core) {
            physical.insert((socket, core));
        }
        if let (Some(i), Some(p)) = (implementer, part) {
            arm_names.insert(arm_core_name(i, p));
        }
    }
    let name = name.unwrap_or_else(|| {
        if arm_names.is_empty() {
            "Unknown".to_string()
        } else {
            arm_names.into_iter().collect::<Vec<_>>().join(" + ")
        }
    });
    // Without topology report the logical count, never mistake socket count for cores.
    let cores = processors.max(1);
    let physical_cores = if physical.is_empty() {
        cores
    } else {
        physical.len() as u32
    };
    (name, cores, physical_cores)
}

fn parse_hex(v: &str) -> Option<u32> {
    u32::from_str_radix(v.trim().trim_start_matches("0x"), 16).ok()
}

/// Human-readable name for an ARM `(implementer, part)` pair; unknown cores
/// fall back to the raw ids so the display is never just "Unknown".
fn arm_core_name(implementer: u32, part: u32) -> String {
    let known = match (implementer, part) {
        (0x41, 0xd03) => "Cortex-A53",
        (0x41, 0xd05) => "Cortex-A55",
        (0x41, 0xd07) => "Cortex-A57",
        (0x41, 0xd08) => "Cortex-A72",
        (0x41, 0xd09) => "Cortex-A73",
        (0x41, 0xd0a) => "Cortex-A75",
        (0x41, 0xd0b) => "Cortex-A76",
        (0x41, 0xd0c) => "Neoverse-N1",
        (0x41, 0xd40) => "Neoverse-V1",
        (0x41, 0xd49) => "Neoverse-N2",
        (0x41, 0xd4f) => "Neoverse-V2",
        (0x61, _) => "Apple Silicon",
        _ => "",
    };
    if !known.is_empty() {
        return format!("ARM {known}");
    }
    format!("ARM (implementer 0x{implementer:02x}, part 0x{part:03x})")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_stat_reads_only_first_complete_line_in_short_chunks() {
        struct Chunked<'a> {
            rest: &'a [u8],
            interrupted: bool,
        }

        impl Read for Chunked<'_> {
            fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
                if !self.interrupted {
                    self.interrupted = true;
                    return Err(io::ErrorKind::Interrupted.into());
                }
                assert!(
                    !self.rest.is_empty(),
                    "attempted to read beyond the aggregate line"
                );
                let limit = out.len().min(3);
                self.rest.read(&mut out[..limit])
            }
        }

        let line = b"cpu  100 2 5 200 10 0 8 9 1 3\n";
        let (total, idle) = parse_stat(std::str::from_utf8(line).unwrap()).unwrap();
        let input = Chunked {
            rest: line,
            interrupted: false,
        };
        assert_eq!(read_aggregate_ticks(input).unwrap(), (total, idle));
    }

    #[test]
    fn cpu_stat_tail_content_does_not_define_usage() {
        let input = b"cpu  100 2 5 200 10 0 8 9 1 3\ncpu0 \xff\nintr 1000\n";
        let expected = parse_stat("cpu  100 2 5 200 10 0 8 9 1 3").unwrap();
        assert_eq!(read_aggregate_ticks(input.as_slice()).unwrap(), expected);
    }

    #[test]
    fn cpu_stat_rejects_truncated_and_nonaggregate_prefixes() {
        assert!(read_aggregate_ticks(b"cpu  100 2 5 200".as_slice()).is_err());
        assert!(read_aggregate_ticks(b"cpu0 1 2 3 4\ncpu  10 20 30 40\n".as_slice()).is_err());
        let mut oversized = b"cpu ".to_vec();
        oversized.extend(std::iter::repeat_n(b'1', 600));
        oversized.push(b'\n');
        assert!(read_aggregate_ticks(oversized.as_slice()).is_err());
    }

    #[test]
    fn guest_time_is_not_counted_twice() {
        assert_eq!(
            parse_stat("cpu 100 20 30 400 50 6 7 8 90 10\n").unwrap(),
            (621, 450)
        );
        assert!(parse_stat("cpu x 0").is_err());
        assert!(parse_stat("intr 1").is_err());
    }

    #[test]
    fn physical_topology_counts_cores_not_sockets_or_threads() {
        let data = "processor: 0\nmodel name : Example x86\nphysical id: 0\ncore id: 0\n\nprocessor: 1\nphysical id: 0\ncore id: 0\n\nprocessor: 2\nphysical id: 0\ncore id: 1\n\nprocessor: 3\nphysical id: 1\ncore id: 0\n";
        assert_eq!(parse_cpuinfo(data), ("Example x86".to_string(), 4, 3));
    }

    #[test]
    fn heterogeneous_arm_and_unknown_ids_are_not_mislabelled() {
        let data = "processor : 0\nCPU implementer : 0x41\nCPU part : 0xd03\n\nprocessor:1\nCPU implementer:0x41\nCPU part:0xd0b\n";
        assert_eq!(
            parse_cpuinfo(data),
            ("ARM Cortex-A53 + ARM Cortex-A76".to_string(), 2, 2)
        );
        assert_eq!(
            arm_core_name(0x51, 0x999),
            "ARM (implementer 0x51, part 0x999)"
        );
    }

    #[test]
    fn cpuinfo_cache_retries_failure_and_reads_success_only_once() {
        let cache = OnceLock::new();
        assert!(cached_cpuinfo(&cache, || Err(io::Error::other("fixture"))).is_err());
        assert!(cache.get().is_none());
        assert_eq!(
            cached_cpuinfo(&cache, || Ok("processor:0\nmodel name: Fixture".into()))
                .unwrap()
                .0,
            "Fixture"
        );
        assert_eq!(
            cached_cpuinfo(&cache, || panic!("cached data must not be read again"))
                .unwrap()
                .0,
            "Fixture"
        );
    }

    #[test]
    fn aarch64_cpuinfo_without_model_name() {
        let data = "processor\t: 0\nBogoMIPS\t: 50.00\nCPU implementer\t: 0x41\nCPU part\t: 0xd0c\n\nprocessor\t: 1\nCPU implementer\t: 0x41\nCPU part\t: 0xd0c\n";
        let (name, cores, _) = parse_cpuinfo(data);
        assert_eq!(name, "ARM Neoverse-N1");
        assert_eq!(cores, 2);
    }

    #[test]
    fn unknown_arm_core_shows_ids_and_model_name_wins() {
        let (n, _, _) =
            parse_cpuinfo("processor\t: 0\nCPU implementer\t: 0xaa\nCPU part\t: 0x123\n");
        assert_eq!(n, "ARM (implementer 0xaa, part 0x123)");
        let (n, _, _) =
            parse_cpuinfo("model name\t: Foo CPU\nCPU implementer\t: 0x41\nCPU part\t: 0xd0c\n");
        assert_eq!(n, "Foo CPU");
        assert_eq!(parse_cpuinfo("processor\t: 0\n").0, "Unknown");
    }

    #[test]
    fn parse_stat_rejects_overflowing_jiffy_totals() {
        let max = u64::MAX;
        assert!(parse_stat(&format!("cpu  {max} 1 0 0 0 0 0 0\n")).is_err());
        assert!(parse_stat(&format!("cpu  0 0 0 {max} 1 0 0 0\n")).is_err());
        let (total, idle) = parse_stat("cpu  10 20 30 40 50 60 70 80 90 100\n").unwrap();
        assert_eq!(total, 360);
        assert_eq!(idle, 90);
    }
}
