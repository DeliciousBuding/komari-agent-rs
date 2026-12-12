// komari-agent-rs: CPU metrics module.
// Reference: upstream komari-agent-go/monitoring/unit/cpu.go

#![allow(unused_imports)]

/// The CPU report's per-run delta; static hardware inquiries never change it.
#[derive(Debug, Clone, Copy, Default)]
pub struct PrevCpu {
    total: u64,
    idle: u64,
}

impl PrevCpu {
    fn observe(&mut self, total: u64, idle: u64) -> f64 {
        let usage = usage_from_ticks(self.total, self.idle, total, idle);
        self.total = total;
        self.idle = idle;
        usage
    }
}

#[derive(Debug, Clone, Copy)]
pub struct CpuIdentity<'a> {
    pub name: &'a str,
    pub cores: u32,
    pub physical_cores: u32,
    pub arch: &'a str,
}

impl Default for CpuIdentity<'_> {
    fn default() -> Self {
        Self {
            name: "Unknown",
            cores: 0,
            physical_cores: 0,
            arch: "Unknown",
        }
    }
}

pub(crate) fn usage_from_ticks(prev_total: u64, prev_idle: u64, total: u64, idle: u64) -> f64 {
    let total_delta = match total.checked_sub(prev_total) {
        Some(delta) if prev_total > 0 && delta > 0 => delta,
        _ => return 0.0,
    };
    let idle_delta = idle.saturating_sub(prev_idle).min(total_delta);
    ((total_delta - idle_delta) as f64 / total_delta as f64) * 100.0
}

#[cfg(target_os = "freebsd")]
pub mod freebsd;
#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(windows)]
pub mod windows;

#[cfg(target_os = "freebsd")]
pub use freebsd::{collect_identity, sample_usage};
#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub use linux::{collect_identity, sample_usage};
#[cfg(target_os = "macos")]
pub use macos::{collect_identity, sample_usage};
#[cfg(windows)]
pub use windows::{collect_identity, sample_usage};

// ── Stub for unsupported platforms ──────────────────────────────────────────
#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "freebsd"
)))]
pub use stub::{collect_identity, sample_usage};

#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "freebsd"
)))]
mod stub {
    use crate::arena::ScratchArena;
    use std::io;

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

    pub fn sample_usage(_prev: &mut super::PrevCpu) -> Result<f64, MetricErr> {
        Ok(0.001)
    }

    pub fn collect_identity(
        _arena: &mut ScratchArena,
    ) -> Result<super::CpuIdentity<'_>, MetricErr> {
        Ok(super::CpuIdentity::default())
    }
}

#[cfg(test)]
mod tests {
    use super::usage_from_ticks;

    // Compare the real report's CPU collector, not process startup or I/O transport.
    #[test]
    #[ignore = "opt-in same-host CPU collector microbenchmark"]
    fn cpu_hot_path_benchmark() {
        use crate::arena::ScratchArena;
        use std::hint::black_box;
        use std::time::Instant;

        const SAMPLES: usize = 11;
        const TICKS: u128 = 800;
        let mut prev = super::PrevCpu::default();
        let mut arena = ScratchArena::new();
        let mut sample = || {
            arena.reset();
            let before = arena.remaining();
            let usage =
                super::sample_usage(black_box(&mut prev)).expect("read native CPU collector");
            black_box(usage);
            before - arena.remaining()
        };
        let mut arena_bytes = 0;
        for _ in 0..64 {
            arena_bytes = sample();
        }
        let mut ns = [0; SAMPLES];
        for time in &mut ns {
            let start = Instant::now();
            for _ in 0..TICKS {
                black_box(sample());
            }
            *time = start.elapsed().as_nanos() / TICKS;
        }
        ns.sort_unstable();
        println!(
            "cpu_hot_path batches={SAMPLES} ticks_per_batch={TICKS} median_ns={} p90_ns={} scratch_bytes={arena_bytes}",
            ns[SAMPLES / 2],
            ns[9],
        );
    }

    #[test]
    fn usage_from_ticks_bounds_normal_delta() {
        assert_eq!(usage_from_ticks(100, 40, 200, 70), 70.0);
    }

    #[test]
    fn usage_from_ticks_handles_counter_reset_or_idle_anomaly() {
        assert_eq!(usage_from_ticks(100, 40, 90, 45), 0.0);
        assert_eq!(usage_from_ticks(100, 80, 200, 60), 100.0);
        assert_eq!(usage_from_ticks(100, 10, 200, 500), 0.0);
    }
}
