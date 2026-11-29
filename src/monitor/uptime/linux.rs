// komari-agent-rs: Linux system uptime — reads /proc/uptime (or $HOST_PROC/uptime).
//
// /proc/uptime format: "uptime_seconds idle_seconds\n"
// Example: "12345.67 12000.12"
// In LXC/LXCFS containers `/proc/uptime` reports container uptime directly
// (matching upstream Go PR #131). When `config.host_proc` is configured for
// host-monitoring from inside a container, reads `<host_proc>/uptime`.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

/// Read system uptime from `/proc/uptime` or `<host_proc>/uptime`.
/// Returns the number of seconds since boot as a `u64`.
pub fn collect_uptime_with_proc(host_proc: &str) -> Result<u64, io::Error> {
    let path = uptime_path(host_proc);
    collect_uptime_from_path(&path)
}

#[allow(dead_code)]
pub fn collect_uptime() -> Result<u64, io::Error> {
    collect_uptime_from_path(Path::new("/proc/uptime"))
}

fn uptime_path(host_proc: &str) -> PathBuf {
    let trimmed = host_proc.trim();
    if trimmed.is_empty() {
        PathBuf::from("/proc/uptime")
    } else {
        Path::new(trimmed).join("uptime")
    }
}

fn collect_uptime_from_path(path: &Path) -> Result<u64, io::Error> {
    let content = fs::read_to_string(path)?;
    parse_uptime(&content)
}

fn parse_uptime(content: &str) -> Result<u64, io::Error> {
    let first = content
        .split_whitespace()
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "empty /proc/uptime"))?;
    let secs: f64 = first
        .parse()
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad uptime: {e}")))?;
    if !secs.is_finite() || secs < 0.0 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "negative or non-finite uptime",
        ));
    }
    Ok(secs as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uptime_honors_host_proc_and_rejects_bad_values() {
        let dir = std::env::temp_dir().join(format!(
            "komari-uptime-test-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("uptime"), "12345.67 11000.00\n").unwrap();

        assert_eq!(uptime_path(""), PathBuf::from("/proc/uptime"));
        assert_eq!(
            collect_uptime_with_proc(dir.to_str().unwrap()).unwrap(),
            12345
        );
        assert!(parse_uptime("").is_err());
        assert!(parse_uptime("-5.0 0.0").is_err());
        assert!(parse_uptime("NaN 0.0").is_err());
        assert!(parse_uptime("inf 0.0").is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
