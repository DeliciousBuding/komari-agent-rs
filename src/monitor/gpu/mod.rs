// komari-agent-rs: GPU detection — platform dispatch via #[cfg] gates.
// Backend order: nvidia-smi CSV → rocm-smi key-scan → sysfs DRM → lspci → DXGI →
// system_profiler → pciconf, with unsupported paths omitted by target.
// Reference: upstream komari-agent-go/monitoring/unit/gpu_*.go
//
// The full backend enum (`GpuBackend` variants for every platform tool) and
// `NoBackend` error form a cross-platform parity surface; on any single target
// most are unused. Allow dead_code for the surface.
#![allow(dead_code)]

use crate::arena::{ArenaErr, MAX_GPUS};
use std::fmt;

#[cfg(target_os = "freebsd")]
mod freebsd;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(windows)]
mod windows;

// ── GpuBackend ─────────────────────────────────────────────────────────────

/// Which detection backend produced the result.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GpuBackend {
    /// No GPU detection backend available or all failed.
    None,
    /// NVIDIA Management Library (`nvidia-smi` CSV mode).
    NvidiaSmi,
    /// AMD ROCm System Management Interface (`rocm-smi` key-scan).
    RocmSmi,
    /// Windows DXGI COM API.
    Dxgi,
    /// Linux `lspci` VGA / 3D / Display scan.
    Lspci,
    /// FreeBSD `pciconf -lv` class=0x03 filter.
    Pciconf,
    /// macOS `system_profiler SPDisplaysDataType -xml` key scan.
    SystemProfiler,
}

impl fmt::Display for GpuBackend {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::None => write!(f, "none"),
            Self::NvidiaSmi => write!(f, "nvidia-smi"),
            Self::RocmSmi => write!(f, "rocm-smi"),
            Self::Dxgi => write!(f, "dxgi"),
            Self::Lspci => write!(f, "lspci"),
            Self::Pciconf => write!(f, "pciconf"),
            Self::SystemProfiler => write!(f, "system_profiler"),
        }
    }
}

// ── GpuInfo ────────────────────────────────────────────────────────────────

/// Hardware metrics for a single GPU device.
#[derive(Debug, Clone)]
pub struct GpuInfo {
    /// Human-readable GPU name (e.g. "NVIDIA GeForce RTX 4090").
    pub name: String,
    /// Total video memory in bytes.
    pub memory_total: u64,
    /// Currently used video memory in bytes.
    pub memory_used: u64,
    /// GPU core utilisation as a percentage (0.0–100.0).
    pub utilization: f64,
    /// GPU temperature in degrees Celsius (preserves decimal precision for
    /// NVIDIA/upstream 1.6.20 parity; non-finite or negative values clamp to 0.0).
    pub temperature: f64,
    /// PCI vendor ID (e.g. 0x10DE for NVIDIA).
    pub vendor_id: u32,
    /// PCI device ID.
    pub device_id: u32,
}

// ── GpuDetectErr ───────────────────────────────────────────────────────────

/// Error type for GPU detection failures.
#[derive(Debug, Clone)]
pub enum GpuDetectErr {
    /// No supported detection backend was found on this system.
    NoBackend,
    /// A subprocess failed to launch or returned a non-zero exit code.
    Subprocess(String),
    /// Output from a tool could not be parsed.
    Parse(String),
    /// More than [`MAX_GPUS`] devices detected (should not happen in practice).
    TooManyGpus,
}

impl From<ArenaErr> for GpuDetectErr {
    fn from(_: ArenaErr) -> Self {
        GpuDetectErr::TooManyGpus
    }
}

impl fmt::Display for GpuDetectErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoBackend => write!(f, "no GPU detection backend available"),
            Self::Subprocess(msg) => write!(f, "subprocess error: {}", msg),
            Self::Parse(msg) => write!(f, "parse error: {}", msg),
            Self::TooManyGpus => write!(f, "too many GPU devices (max {})", MAX_GPUS),
        }
    }
}

/// Parse a GPU temperature string (optionally suffixed with `C`), preserving
/// decimal precision and falling back to `0.0` for missing, negative, or
/// non-finite values. Mirrors upstream Go PR #139 (`parseTemperatureValue`).
pub(crate) fn parse_temperature(raw: &str) -> f64 {
    let cleaned = raw.trim().trim_end_matches('C').trim();
    if cleaned.is_empty() {
        return 0.0;
    }
    match cleaned.parse::<f64>() {
        Ok(val) if val.is_finite() && val >= 0.0 => val,
        _ => 0.0,
    }
}

// ── Platform dispatch ─────────────────────────────────────────────────────

#[cfg(target_os = "linux")]
#[allow(unused_imports)]
pub use linux::detect as detect_gpus;

#[cfg(windows)]
#[allow(unused_imports)]
pub use windows::detect as detect_gpus;

#[cfg(target_os = "macos")]
#[allow(unused_imports)]
pub use macos::detect as detect_gpus;

#[cfg(target_os = "freebsd")]
#[allow(unused_imports)]
pub use freebsd::detect as detect_gpus;

#[cfg(not(any(
    target_os = "linux",
    windows,
    target_os = "macos",
    target_os = "freebsd"
)))]
pub fn detect_gpus() -> Result<(GpuBackend, SmallVec<GpuInfo, MAX_GPUS>), GpuDetectErr> {
    Err(GpuDetectErr::NoBackend)
}

#[cfg(test)]
mod tests {
    use super::parse_temperature;

    #[test]
    fn parse_temperature_preserves_decimals_and_rejects_invalid() {
        assert_eq!(parse_temperature("42"), 42.0);
        assert_eq!(parse_temperature("42.5"), 42.5);
        assert_eq!(parse_temperature("42.125 C"), 42.125);
        assert_eq!(parse_temperature("  68.75C  "), 68.75);
        assert_eq!(parse_temperature(""), 0.0);
        assert_eq!(parse_temperature("N/A"), 0.0);
        assert_eq!(parse_temperature("-12.5"), 0.0);
        assert_eq!(parse_temperature("NaN"), 0.0);
        assert_eq!(parse_temperature("inf"), 0.0);
    }
}
