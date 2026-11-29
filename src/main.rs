mod arena;
mod autodiscovery;
mod config;
mod crypto;
mod dns;
mod file_control;
mod gzip;
mod http;
mod inflate;
mod json;
mod monitor;
mod protocol;
mod proxy;
mod server;
#[path = "process.rs"]
mod subprocess;
mod tls;
mod ws;

#[cfg(feature = "terminal")]
mod terminal;

#[cfg(feature = "self-update")]
mod update;

use std::env;
use std::process;

fn main() {
    let args: Vec<String> = env::args().collect();
    let mut config = config::Config::default();

    if let Err(e) = config::parse_args(&mut config, &args) {
        eprintln!("Error parsing arguments: {:?}", e);
        eprintln!("Usage: komari-agent --endpoint <url> --token <token> [options]");
        eprintln!("Run 'komari-agent --help' for the full list of options.");
        process::exit(1);
    }

    config::load_env(&mut config);

    // Layer 3 (highest priority): JSON config file overrides flags + env.
    // Matches Go's load order (flag → env → --config file).
    if !config.config_file.is_empty() {
        let path = config.config_file.clone();
        if let Err(e) = config::load_json_config(&mut config, &path) {
            eprintln!("Error loading config file '{}': {:?}", path, e);
            process::exit(1);
        }
    }

    if let Err(e) = config::validate(&config) {
        eprintln!("Configuration error: {:?}", e);
        process::exit(1);
    }

    if !config.auto_discovery_key.is_empty() {
        if let Err(e) = autodiscovery::resolve_token(&mut config) {
            eprintln!("Auto-discovery error: {e}");
            process::exit(1);
        }
        if let Err(e) = config::validate(&config) {
            eprintln!("Configuration error after auto-discovery: {:?}", e);
            process::exit(1);
        }
    }

    // http:// endpoint → auto --http-only. Plain HTTP has no TLS so WS upgrade
    // (wss) is impossible; force HTTP POST report. Typical case: agent + server
    // on the same host, server bound to 127.0.0.1 (Go used http://127.0.0.1:PORT).
    if config.endpoint.starts_with("http://") && !config.http_only {
        eprintln!(
            "[komari] http:// endpoint -> auto-enabling --http-only (no TLS, HTTP POST only)"
        );
        config.http_only = true;
    }

    // Self-update check (feature-gated). Runs once at startup when auto-update
    // is enabled; a successful replacement re-execs and the new binary takes
    // over. Failure is non-fatal — we proceed with the current binary.
    #[cfg(feature = "self-update")]
    if !config.disable_auto_update {
        match update::check_and_update(env!("CARGO_PKG_VERSION"), &config) {
            Ok(true) => {
                // Unix success re-execs and does not return. On Windows the
                // installed file is for the next supervisor-controlled launch.
                eprintln!(
                    "[komari] new executable installed; restart pending, current process unchanged"
                );
            }
            Ok(false) => { /* up to date */ }
            Err(e) => {
                eprintln!("[komari] WARN: self-update check failed: {:?}", e);
            }
        }
    }

    server::run(&config);
}

#[cfg(test)]
mod guard_tests {
    use super::config::Config;
    use std::collections::BTreeSet;

    /// Direct dependencies allowed in Cargo.toml. Adding any other crate
    /// (especially async runtimes, serde, clap, or HTTP/WS frameworks) violates
    /// the <2 MiB / minimal-RSS architecture and must fail tests immediately.
    const ALLOWED_DIRECT_DEPS: &[&str] = &["rustls", "ring"];

    /// Exact transitive crate allowlist locked in Cargo.lock. Any unexpected
    /// dependency expansion requires explicit architectural review.
    const ALLOWED_LOCK_CRATES: &[&str] = &[
        "cc",
        "cfg-if",
        "find-msvc-tools",
        "getrandom",
        "komari-agent-rs",
        "libc",
        "once_cell",
        "ring",
        "rustls",
        "rustls-pki-types",
        "rustls-webpki",
        "shlex",
        "subtle",
        "untrusted",
        "wasi",
        "windows-sys",
        "windows-targets",
        "windows_aarch64_gnullvm",
        "windows_aarch64_msvc",
        "windows_i686_gnu",
        "windows_i686_gnullvm",
        "windows_i686_msvc",
        "windows_x86_64_gnu",
        "windows_x86_64_gnullvm",
        "windows_x86_64_msvc",
        "zeroize",
    ];

    fn check_cargo_toml_deps(toml: &str) -> Result<(), String> {
        let allowed: BTreeSet<&str> = ALLOWED_DIRECT_DEPS.iter().copied().collect();
        let mut section = String::new();
        for raw_line in toml.lines() {
            let line = raw_line.split('#').next().unwrap_or("").trim();
            if line.is_empty() {
                continue;
            }
            if line.starts_with('[') && line.ends_with(']') {
                section = line[1..line.len() - 1].trim().to_string();
                continue;
            }
            if matches!(
                section.as_str(),
                "dependencies" | "dev-dependencies" | "build-dependencies"
            ) || section.ends_with(".dependencies")
                || section.ends_with(".dev-dependencies")
                || section.ends_with(".build-dependencies")
            {
                if let Some((dep, _)) = line.split_once('=') {
                    let dep = dep.trim().trim_matches('"');
                    if !allowed.contains(dep) {
                        return Err(format!(
                            "forbidden dependency '{dep}' in [{section}]; allowed direct deps: {ALLOWED_DIRECT_DEPS:?}"
                        ));
                    }
                }
            }
        }
        Ok(())
    }

    fn check_cargo_lock_crates(lock: &str) -> Result<(), String> {
        let allowed: BTreeSet<&str> = ALLOWED_LOCK_CRATES.iter().copied().collect();
        let mut unexpected = Vec::new();
        for line in lock.lines() {
            let trimmed = line.trim();
            if let Some(rest) = trimmed.strip_prefix("name = \"")
                && let Some(name) = rest.strip_suffix('"')
                && !allowed.contains(name)
            {
                unexpected.push(name.to_string());
            }
        }
        if unexpected.is_empty() {
            Ok(())
        } else {
            Err(format!(
                "unexpected crates in Cargo.lock: {unexpected:?}; review binary/RSS budget before expanding dependency graph"
            ))
        }
    }

    #[test]
    fn guard_dependency_graph_stays_minimal() {
        let cargo_toml = include_str!("../Cargo.toml");
        let cargo_lock = include_str!("../Cargo.lock");
        check_cargo_toml_deps(cargo_toml).unwrap();
        check_cargo_lock_crates(cargo_lock).unwrap();

        // Self-verify guard rejects forbidden bloat crates.
        assert!(check_cargo_toml_deps("[dependencies]\ntokio = \"1\"\n").is_err());
        assert!(check_cargo_toml_deps("[dev-dependencies]\nserde = \"1\"\n").is_err());
        assert!(check_cargo_lock_crates("[[package]]\nname = \"tokio\"\n").is_err());
    }

    #[test]
    fn guard_default_deny_security_posture_and_secret_redaction() {
        let cfg = Config::default();
        assert!(cfg.disable_web_ssh, "WebSSH/file control must default off");
        assert!(cfg.disable_exec, "one-shot exec must default off");
        assert!(cfg.disable_auto_update, "self-update must default off");
        assert!(
            !cfg.ignore_unsafe_cert,
            "TLS verification must default enabled"
        );
        assert_eq!(cfg.protocol_version, 2, "only v2 protocol is supported");
        assert_eq!(cfg.interval, 3.0, "default report interval must match Go");

        let mut with_secrets = Config::default();
        with_secrets.token = "guard-secret-token-canary".into();
        with_secrets.auto_discovery_key = "guard-discovery-key-canary".into();
        let snap = String::from_utf8(with_secrets.startup_config_json()).unwrap();
        assert!(!snap.contains("guard-secret-token-canary"));
        assert!(!snap.contains("guard-discovery-key-canary"));
        assert!(snap.contains("[REDACTED]"));
    }
}
