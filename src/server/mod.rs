//! Server orchestration: WebSocket event loop, reconnection, heartbeat,
//! and server-message dispatch.
//!
//! This is the agent's runtime backbone after config loading.  It runs a
//! single-threaded, never-returning loop that:
//!
//! 1. Initialises TLS (OS-native root certificates via rustls/ring)
//! 2. Uploads basic system info (once, then periodically)
//! 3. Connects to the Komari server via WebSocket
//! 4. Sends heartbeats, reads/dispatches server messages
//! 5. Reconnects on connection loss with protocol FSM + backoff
//!
//! # Architecture (post-refactor)
//!
//! `run()` delegates to [`reconnection::run_reconnection_loop`], which owns
//! the full connect→maintain→reconnect lifecycle driven by:
//! - [`crate::protocol::fsm::ProtocolFsm`] — 3-strike WS→HTTP fallback (v2 only)
//! - [`backoff::Backoff`] — exponential retry delays
//! - [`update_basic_info`] — periodic system-info refresh
//! - [`build_static_heartbeat`] — fallback heartbeat (until monitor wired)

pub mod backoff;
#[cfg(feature = "ping")]
pub mod ping_http;
#[cfg(feature = "ping")]
pub mod ping_icmp;
#[cfg(feature = "ping")]
pub mod ping_tcp;
pub mod reconnection;
pub mod task;

use crate::config::Config;
use crate::protocol::v2;
use std::sync::Arc;

// ═══════════════════════════════════════════════════════════════════════════
// Logging shim — switch to `log` crate when it lands in Cargo.toml.
// ═══════════════════════════════════════════════════════════════════════════

macro_rules! info {
    ($($arg:tt)*) => (eprintln!("[komari] {}", format!($($arg)*)));
}
#[allow(unused_macros)]
macro_rules! error {
    ($($arg:tt)*) => (eprintln!("[komari] ERROR: {}", format!($($arg)*)));
}
#[allow(unused_macros)]
macro_rules! debug {
    ($($arg:tt)*) => {
        if cfg!(debug_assertions) {
            eprintln!("[komari] DEBUG: {}", format!($($arg)*));
        }
    };
}

// ═══════════════════════════════════════════════════════════════════════════
// Public API
// ═══════════════════════════════════════════════════════════════════════════

/// Main entry point for the agent runtime.  **Never returns.**
///
/// Delegates all orchestration to [`reconnection::run_reconnection_loop`].
pub fn run(config: &Config) -> ! {
    reconnection::run_reconnection_loop(config)
}

// ═══════════════════════════════════════════════════════════════════════════
// Basic info upload (periodic — called from reconnection loop)
// ═══════════════════════════════════════════════════════════════════════════

/// Upload basic system identification via the v2 JSON-RPC endpoint.
/// Called after connection and periodically during healthy sessions.
pub(super) fn update_basic_info(
    config: &Config,
    tls_cfg: &Arc<rustls::ClientConfig>,
    dial: &crate::proxy::Dialer,
) -> Result<(), String> {
    let url = format!(
        "{}{}?token={}",
        config.endpoint.trim_end_matches('/'),
        crate::protocol::fsm::RPC_PATH,
        crate::ws::url_encode(&config.token)
    );
    let body = build_basic_info_v2(config);
    match crate::http::http_post(&url, &body, "application/json", None, &[], tls_cfg, dial) {
        Ok(resp) if resp.status_code == 200 => {
            v2::validate_response(&resp.body).map_err(str::to_string)?;
            info!("Basic info uploaded (v2)");
            Ok(())
        }
        Ok(resp) => Err(format!(
            "Basic info upload returned HTTP {}",
            resp.status_code
        )),
        Err(e) => Err(format!("Basic info transport error: {e}")),
    }
}

/// Collect static system identification from every collector and encode as
/// flat JSON (the inner v2 `info` object).
///
/// Field set matches Go `uploadBasicInfo` exactly:
/// cpu_name, cpu_cores, cpu_physical_cores, arch, os, kernel_version, ipv4,
/// ipv6, mem_total, swap_total, disk_total, gpu_name, virtualization, version.
fn collect_basic_info(config: &Config) -> Vec<u8> {
    let mut arena = crate::arena::ScratchArena::new();
    let mut buf = vec![0u8; 2048];
    let len = {
        let mut j = crate::json::JsonBuf::new(&mut buf);
        let _ = encode_basic_info(&mut j, &mut arena, config);
        j.finish().len()
    };
    buf.truncate(len);
    buf
}

/// Encode the basic-info JSON into `j`.  Each collector is best-effort: a
/// failure yields a sensible default rather than aborting the whole payload.
fn encode_basic_info(
    j: &mut crate::json::JsonBuf,
    arena: &mut crate::arena::ScratchArena,
    config: &Config,
) -> Result<(), crate::json::JsonErr> {
    use crate::json::Field;

    let cpu = crate::monitor::cpu::collect_identity(arena).unwrap_or_default();

    let os = crate::monitor::os::collect();
    let mem = crate::monitor::mem::collect(config);
    let disks = crate::monitor::disk::collect(config);
    let (disk_total, _) = crate::monitor::disk::aggregate(&disks);
    let (ipv4, ipv6) = crate::monitor::ip::collect_ip(config).unwrap_or((None, None));
    let gpu_name = crate::monitor::gpu::detect_gpus()
        .ok()
        .and_then(|(_, gpus)| gpus.as_slice().first().map(|g| g.name.clone()))
        .unwrap_or_default();
    let virt = crate::monitor::virtualization::detect();

    j.begin_obj()?;
    write_cpu_identity(j, cpu)?;
    j.str_field(Field::Os, &os.name)?;
    j.str_field(Field::KernelVersion, &os.kernel_version)?;
    j.str_field(Field::Ipv4, ipv4.as_deref().unwrap_or(""))?;
    j.str_field(Field::Ipv6, ipv6.as_deref().unwrap_or(""))?;
    j.u64_field(Field::MemTotal, mem.total)?;
    j.u64_field(Field::SwapTotal, mem.swap_total)?;
    j.u64_field(Field::DiskTotal, disk_total)?;
    j.str_field(Field::GpuName, &gpu_name)?;
    j.str_field(Field::Virtualization, virt)?;
    j.str_field(Field::Version, env!("CARGO_PKG_VERSION"))?;
    j.end_obj()?;
    Ok(())
}

fn write_cpu_identity(
    j: &mut crate::json::JsonBuf,
    cpu: crate::monitor::cpu::CpuIdentity<'_>,
) -> Result<(), crate::json::JsonErr> {
    use crate::json::Field;
    j.str_field(Field::CpuName, cpu.name)?;
    j.u64_field(Field::CpuCores, cpu.cores as u64)?;
    j.u64_field(Field::CpuPhysicalCores, cpu.physical_cores as u64)?;
    j.str_field(Field::Arch, cpu.arch)
}

#[cfg(test)]
#[test]
fn basic_info_cpu_wire_has_identity_only_without_native_io() {
    let mut buf = [0; 128];
    let mut j = crate::json::JsonBuf::new(&mut buf);
    j.begin_obj().unwrap();
    write_cpu_identity(
        &mut j,
        crate::monitor::cpu::CpuIdentity {
            name: "Fixture CPU",
            cores: 8,
            physical_cores: 4,
            arch: "fixture",
        },
    )
    .unwrap();
    j.end_obj().unwrap();
    assert_eq!(
        j.finish(),
        br#"{"cpu_name":"Fixture CPU","cpu_cores":8,"cpu_physical_cores":4,"arch":"fixture"}"#
    );
}

fn build_basic_info_v2(config: &Config) -> Vec<u8> {
    let info = collect_basic_info(config);
    // Wrap as JSON-RPC notification: {"jsonrpc":"2.0","method":"agent.basicInfo","params":{"info":<info>}}
    let mut params = Vec::with_capacity(info.len() + 20);
    params.extend_from_slice(b"{\"info\":");
    params.extend_from_slice(&info);
    params.push(b'}');
    v2::new_notification(v2::METHOD_AGENT_BASIC_INFO, &params)
}
