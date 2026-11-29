// komari-agent-rs: hand-rolled CLI + env + JSON config parser.
// The implementation intentionally avoids clap and serde to keep the core small.
//
// Config order matches Go flag.go struct exactly, plus user-requested fields:
//   debug_log, exclude_mountpoints
//
// References:
//   upstream komari-agent-go/cmd/flags/flag.go  (struct + tags)
//   upstream komari-agent-go/cmd/root.go        (cobra init + env loader)
//   komari-agent-rs/docs/architecture.md (module and resource boundaries)

// Main loads CLI, environment and JSON configuration in that order; JSON wins.
// The config tokenizer owns typed configuration values. Cold-path RPC/release
// field extraction uses the shared json module.
#![allow(dead_code)]

use std::env;
use std::fmt;
use std::fs;
use std::io::Read;
use std::str::FromStr;

// ============================================================================
// ConfigErr — unified error type for all config operations
// ============================================================================

#[derive(Debug, Clone)]
pub enum ConfigErr {
    /// A flag that requires a value was provided without one.
    MissingValue(String),
    /// A flag value could not be parsed (e.g. "abc" for --interval).
    InvalidValue {
        flag: String,
        value: String,
        reason: String,
    },
    /// The config file path does not exist.
    FileNotFound(String),
    /// The config file could not be read.
    FileReadError { path: String, error: String },
    /// The config file contains invalid JSON.
    JsonError(String),
    /// Post-load validation failed (e.g. missing required fields).
    Validation(String),
}

impl fmt::Display for ConfigErr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingValue(flag) => write!(f, "missing value for flag '{}'", flag),
            Self::InvalidValue {
                flag,
                value,
                reason,
            } => write!(
                f,
                "invalid value '{}' for flag '{}': {}",
                value, flag, reason
            ),
            Self::FileNotFound(path) => write!(f, "config file not found: {}", path),
            Self::FileReadError { path, error } => {
                write!(f, "failed to read config file '{}': {}", path, error)
            }
            Self::JsonError(msg) => write!(f, "JSON parse error: {}", msg),
            Self::Validation(msg) => write!(f, "config validation error: {}", msg),
        }
    }
}

impl std::error::Error for ConfigErr {}

// ============================================================================
// Config — all 32 fields matching Go agent + user-requested additions
// ============================================================================

#[derive(Debug, Clone)]
pub struct Config {
    // -- Required (no defaults) --
    pub endpoint: String, // AGENT_ENDPOINT, --endpoint / -e
    pub token: String,    // AGENT_TOKEN,    --token / -t

    // -- Timing --
    pub interval: f64, // AGENT_INTERVAL,             --interval / -i,          default 3.0
    pub info_report_interval: u64, // AGENT_INFO_REPORT_INTERVAL, --info-report-interval,   default 5 (min)
    pub reconnect_interval: u64, // AGENT_RECONNECT_INTERVAL,   --reconnect-interval / -c, default 5 (sec)
    pub max_retries: u64,        // AGENT_MAX_RETRIES,          --max-retries / -r,       default 10

    // -- Feature toggles --
    pub disable_web_ssh: bool, // AGENT_DISABLE_WEB_SSH,    --disable-web-ssh,         default true
    /// Independent gate for one-shot remote exec (`agent.exec`).
    /// Defaults to true independently of disable_web_ssh in every config source.
    pub disable_exec: bool, // AGENT_DISABLE_EXEC,       --disable-exec,            default true
    pub disable_auto_update: bool, // AGENT_DISABLE_AUTO_UPDATE, --disable-auto-update,     default true
    pub disable_compression: bool, // AGENT_DISABLE_COMPRESSION, --disable-compression,     default false
    pub http_only: bool, // AGENT_HTTP_ONLY, --http-only, default false (DPI/middlebox escape hatch: skip WS, report over HTTP only)
    pub enable_gpu: bool, // AGENT_ENABLE_GPU,          --gpu,                     default false
    pub ignore_unsafe_cert: bool, // AGENT_IGNORE_UNSAFE_CERT,  --ignore-unsafe-cert / -u, default false
    pub debug_log: bool, // AGENT_DEBUG_LOG,           --debug-log,               default false
    pub show_warning: bool, // AGENT_SHOW_WARNING,        --show-warning,            default false
    pub get_ip_addr_from_nic: bool, // AGENT_GET_IP_ADDR_FROM_NIC, --get-ip-addr-from-nic,  default false
    pub memory_include_cache: bool, // AGENT_MEMORY_INCLUDE_CACHE, --memory-include-cache,  default false
    pub memory_report_raw_used: bool, // AGENT_MEMORY_REPORT_RAW_USED, --memory-report-raw-used / --memory-exclude-bcf, default false
    #[allow(dead_code)]
    pub memory_mode_available: bool, // AGENT_MEMORY_MODE_AVAILABLE, deprecated,             default false

    // -- Network --
    pub prefer_ip_version: String, // AGENT_PREFER_IP_VERSION, --prefer-ip-version,       default ""
    pub custom_ipv4: String,       // AGENT_CUSTOM_IPV4,       --custom-ipv4,             default ""
    pub custom_ipv6: String,       // AGENT_CUSTOM_IPV6,       --custom-ipv6,             default ""
    pub custom_dns: Vec<String>, // AGENT_CUSTOM_DNS,        --custom-dns,              default [] (comma-sep)

    // -- Lists (Go uses comma/semicolon-separated strings; we store as Vec) --
    pub include_nics: Vec<String>, // AGENT_INCLUDE_NICS,        --include-nics,        default [] (comma-sep)
    pub exclude_nics: Vec<String>, // AGENT_EXCLUDE_NICS,        --exclude-nics,        default [] (comma-sep)
    pub include_mountpoints: Vec<String>, // AGENT_INCLUDE_MOUNTPOINTS, --include-mountpoints, default [] (semicolon-sep)
    pub exclude_mountpoints: Vec<String>, // AGENT_EXCLUDE_MOUNTPOINTS, --exclude-mountpoints, default [] (semicolon-sep)

    // -- Other --
    pub protocol_version: u8, // AGENT_PROTOCOL_VERSION, --protocol-version,       default 2
    pub month_rotate: u8,     // AGENT_MONTH_ROTATE,     --month-rotate,           default 0
    pub auto_discovery_key: String, // AGENT_AUTO_DISCOVERY_KEY, --auto-discovery,     default ""
    pub host_proc: String,    // HOST_PROC,              --host-proc,              default ""
    pub config_file: String,  // AGENT_CONFIG_FILE,      --config,                 default ""
}

// ============================================================================
// Default — mirrors user-specified defaults (differs from Go in a few spots)
// ============================================================================

impl Default for Config {
    fn default() -> Self {
        Self {
            endpoint: String::new(),
            token: String::new(),
            interval: 3.0,
            info_report_interval: 5,
            reconnect_interval: 5,
            max_retries: 10,
            disable_web_ssh: true,
            disable_exec: true,
            disable_auto_update: true,
            disable_compression: false,
            http_only: false,
            enable_gpu: false,
            ignore_unsafe_cert: false,
            debug_log: false,
            show_warning: false,
            get_ip_addr_from_nic: false,
            memory_include_cache: false,
            memory_report_raw_used: false,
            memory_mode_available: false,
            prefer_ip_version: String::new(),
            custom_ipv4: String::new(),
            custom_ipv6: String::new(),
            custom_dns: Vec::new(),
            include_nics: Vec::new(),
            exclude_nics: Vec::new(),
            include_mountpoints: Vec::new(),
            exclude_mountpoints: Vec::new(),
            protocol_version: 2,
            month_rotate: 0,
            auto_discovery_key: String::new(),
            host_proc: String::new(),
            config_file: String::new(),
        }
    }
}

// ============================================================================
// FromStr helpers — friendly error messages for CLI/env/JSON value parsing
// ============================================================================

/// Parse a string into f64 with a friendly error message keyed by flag name.
pub fn parse_f64(flag: &str, raw: &str) -> Result<f64, ConfigErr> {
    f64::from_str(raw).map_err(|_| ConfigErr::InvalidValue {
        flag: flag.to_string(),
        value: raw.to_string(),
        reason: "expected a number (e.g. 1.0, 2.5)".to_string(),
    })
}

/// Parse a string into u64 with a friendly error message keyed by flag name.
pub fn parse_u64(flag: &str, raw: &str) -> Result<u64, ConfigErr> {
    u64::from_str(raw).map_err(|_| ConfigErr::InvalidValue {
        flag: flag.to_string(),
        value: raw.to_string(),
        reason: "expected a non-negative integer (e.g. 5, 10)".to_string(),
    })
}

/// Parse a string into u8 with a friendly error message keyed by flag name.
pub fn parse_u8(flag: &str, raw: &str) -> Result<u8, ConfigErr> {
    u8::from_str(raw).map_err(|_| ConfigErr::InvalidValue {
        flag: flag.to_string(),
        value: raw.to_string(),
        reason: "expected an integer in range 0–255".to_string(),
    })
}

/// Parse a string into bool with a friendly error message.
/// Accepts: true/false, 1/0, yes/no, on/off (case-insensitive).
pub fn parse_bool(flag: &str, raw: &str) -> Result<bool, ConfigErr> {
    match raw.to_lowercase().as_str() {
        "true" | "1" | "yes" | "on" => Ok(true),
        "false" | "0" | "no" | "off" => Ok(false),
        _ => Err(ConfigErr::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            reason: "expected true/false, 1/0, yes/no, or on/off".to_string(),
        }),
    }
}

/// Parse an optional bool value. `None` means the flag was present without a value → true.
pub fn parse_bool_opt(flag: &str, raw: Option<&str>) -> Result<bool, ConfigErr> {
    match raw {
        None => Ok(true),
        Some(v) => parse_bool(flag, v),
    }
}

/// Require a non-empty value for a flag, returning MissingValue if absent.
fn require_val<'a>(flag: &str, raw: Option<&'a str>) -> Result<&'a str, ConfigErr> {
    match raw {
        Some(v) if !v.is_empty() => Ok(v),
        _ => Err(ConfigErr::MissingValue(flag.to_string())),
    }
}

// ============================================================================
// String → Vec<String> helpers (matching Go separators)
// ============================================================================

/// Split a comma-separated string, trimming whitespace and dropping empty segments.
fn split_comma(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Split a semicolon-separated string, trimming whitespace and dropping empty segments.
fn split_semicolon(raw: &str) -> Vec<String> {
    raw.split(';')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

// ============================================================================
// parse_args — hand-rolled CLI flag parser (~150 lines, no clap)
// ============================================================================
//
// Supports:
//   --flag value        (long with space-separated value)
//   --flag=value        (long with =value)
//   --bool-flag         (long boolean, no value → true)
//   -f value            (short flag)
//   --                  (end of flags)
//
// Unknown flags are silently ignored (matching Go's UnknownFlags = true).

/// Full `--help` text. Kept as a pure function (no I/O, no exit) so it can be
/// unit-tested for completeness — `parse_args` prints it and exits on `-h`/`--help`.
pub fn help_text() -> &'static str {
    "komari-agent-rs — lightweight Rust Komari monitoring agent\n\
     \n\
     Usage:\n  \
     komari-agent --endpoint <url> --token <token> [options]\n  \
     komari-agent --config <file>                 [options]\n\
     \n\
     Required (unless --config provides them):\n  \
     --endpoint <url>        Komari server URL (wss:// or https://), e.g. https://status.example.com\n  \
     --token <token>         Client token from the Komari console\n\
     \n\
     Connection & protocol:\n  \
     --config <file>                 JSON config file (highest priority; overrides flags + env)\n  \
     --interval <sec>                Report interval in seconds (default 3.0)\n  \
     --info-report-interval <min>    basicInfo upload interval (default 5 minutes)\n  \
     --reconnect-interval <sec>      Reconnect backoff (default 5)\n  \
     --max-retries <n>               Warning threshold; retrying continues (default 10)\n  \
     --protocol-version <2>          Wire protocol (only 2 is supported)\n  \
     --http-only                     DPI/middlebox escape hatch: report over HTTP POST only, never WS\n  \
     --ignore-unsafe-cert            Skip TLS certificate verification (insecure)\n\
     \n\
     Network / dialer:\n  \
     --custom-dns <ip;ip>            Override resolver addresses\n  \
     --prefer-ip-version <4|6>       Prefer IPv4 or IPv6 (Happy Eyeballs still races both)\n  \
     --custom-ipv4 <ip>              Override reported public IPv4\n  \
     --custom-ipv6 <ip>              Override reported public IPv6\n  \
     --include-nics <name,name>      Only report these NICs\n  \
     --exclude-nics <name,name>      Drop these NICs\n  \
     --include-mountpoints <mp;mp>   Only report these mountpoints\n  \
     --exclude-mountpoints <mp;mp>   Drop these mountpoints\n  \
     --get-ip-addr-from-nic          Derive public IP from a NIC instead of an external service\n\
     \n\
     Metrics:\n  \
     --gpu                           Enable GPU collector\n  \
     --memory-include-cache          Include OS cache/buffers in memory usage\n  \
     --memory-report-raw-used        Report raw used memory (alias: --memory-exclude-bcf)\n  \
     --month-rotate <1-28>           Day of month network counters reset (default 1)\n\
     \n\
     Behavior:\n  \
     --disable-web-ssh               Disable remote terminal (WebSSH)\n  \
     --disable-exec                 Disable one-shot remote exec (default true; independent of WebSSH)\n  \
     --disable-auto-update           Disable GitHub Releases self-update\n  \
     --disable-compression           Disable gzip (HTTP) and permessage-deflate (WS)\n  \
     --debug-log                     Verbose debug logging\n  \
     --show-warning                  Show non-fatal warnings\n  \
     --host-proc <path>              Host /proc path (for container host mode)\n  \
     --auto-discovery <key>          Auto-discovery shared key\n\
     \n\
     Meta:\n  \
     -h, --help                      Show this help and exit\n  \
     -V, --version                   Show version and exit\n\
     \n\
     Environment: every flag has an AGENT_<NAME> equivalent (e.g. AGENT_HTTP_ONLY=1).\n\
     Unknown flags are ignored (Go-compatible).\n"
}

/// Compiled feature set as a comma-separated string (`none` when empty) —
/// shared by `--version` and the startup-config snapshot.
#[allow(clippy::vec_init_then_push, unused_mut)] // feature set is cfg-gated; cannot be a literal
fn compiled_features_csv() -> String {
    let mut features: Vec<&str> = Vec::new();
    #[cfg(feature = "ping")]
    features.push("ping");
    #[cfg(feature = "gpu-detection")]
    features.push("gpu-detection");
    #[cfg(feature = "terminal")]
    features.push("terminal");
    #[cfg(feature = "self-update")]
    features.push("self-update");
    if features.is_empty() {
        "none".to_string()
    } else {
        features.join(",")
    }
}

/// `--version` text.
///
/// Includes the compiled feature set so operators can verify at a glance that
/// a deployment has the expected capabilities (e.g. `ping`). A default build
/// that silently dropped ping previously surfaced as 100% packet loss in
/// Komari while the network was fine.
pub fn version_text() -> String {
    format!(
        "komari-agent-rs {} (features: {})",
        env!("CARGO_PKG_VERSION"),
        compiled_features_csv()
    )
}

// ============================================================================
// Startup-config snapshot (v2 `agent.startupConfig`)
// ============================================================================

/// Marker sent in place of a configured secret value.
///
/// The upstream Go agent uploads the complete config **including
/// credentials** (`CaptureStartupConfig`: "No fields, credentials, false
/// values or empty values are omitted"). We deliberately deviate: the
/// snapshot is an audit surface for fleet posture (`http_only`,
/// `include_nics`, intervals, ...), where credentials add no audit value
/// while expanding token exposure to the server process and every admin
/// panel response. Empty secrets stay empty so set/unset state remains
/// auditable.
const REDACTED: &str = "[REDACTED]";

impl Config {
    /// Build the v2 `agent.startupConfig` config payload: every effective
    /// field with snake_case keys mirroring the Go agent's JSON tags, plus
    /// `version`/`features` build stamps. Cold path (admin-initiated
    /// request), so heap allocation is fine.
    pub fn startup_config_json(&self) -> Vec<u8> {
        let mut b = SnapshotBuilder::new();
        b.str_field("endpoint", &self.endpoint);
        b.redacted_field("token", &self.token);
        b.f64_field("interval", self.interval);
        b.u64_field("info_report_interval", self.info_report_interval);
        b.u64_field("reconnect_interval", self.reconnect_interval);
        b.u64_field("max_retries", self.max_retries);
        b.bool_field("disable_web_ssh", self.disable_web_ssh);
        b.bool_field("disable_exec", self.disable_exec);
        b.bool_field("disable_auto_update", self.disable_auto_update);
        b.bool_field("disable_compression", self.disable_compression);
        b.bool_field("http_only", self.http_only);
        b.bool_field("enable_gpu", self.enable_gpu);
        b.bool_field("ignore_unsafe_cert", self.ignore_unsafe_cert);
        b.bool_field("debug_log", self.debug_log);
        b.bool_field("show_warning", self.show_warning);
        b.bool_field("get_ip_addr_from_nic", self.get_ip_addr_from_nic);
        b.bool_field("memory_include_cache", self.memory_include_cache);
        b.bool_field("memory_report_raw_used", self.memory_report_raw_used);
        b.bool_field("memory_mode_available", self.memory_mode_available);
        b.str_field("prefer_ip_version", &self.prefer_ip_version);
        b.str_field("custom_ipv4", &self.custom_ipv4);
        b.str_field("custom_ipv6", &self.custom_ipv6);
        b.str_list("custom_dns", &self.custom_dns);
        b.str_list("include_nics", &self.include_nics);
        b.str_list("exclude_nics", &self.exclude_nics);
        b.str_list("include_mountpoints", &self.include_mountpoints);
        b.str_list("exclude_mountpoints", &self.exclude_mountpoints);
        b.u64_field("protocol_version", u64::from(self.protocol_version));
        b.u64_field("month_rotate", u64::from(self.month_rotate));
        b.redacted_field("auto_discovery_key", &self.auto_discovery_key);
        b.str_field("host_proc", &self.host_proc);
        b.str_field("config_file", &self.config_file);
        // Build stamps (ours, not upstream): make fleet drift visible in the
        // admin UI snapshot without shelling into the node.
        b.str_field("version", env!("CARGO_PKG_VERSION"));
        b.str_field("features", &compiled_features_csv());
        b.finish()
    }
}

/// Minimal JSON object builder for the snapshot. The startup-config path is
/// cold (one admin request at a time), so this favours clarity over the
/// zero-alloc `crate::json::JsonBuf` discipline used on hot paths.
struct SnapshotBuilder {
    out: Vec<u8>,
    first: bool,
}

impl SnapshotBuilder {
    fn new() -> Self {
        Self {
            out: vec![b'{'],
            first: true,
        }
    }

    fn key(&mut self, name: &str) {
        if !self.first {
            self.out.push(b',');
        }
        self.first = false;
        self.out.push(b'"');
        self.out.extend_from_slice(name.as_bytes());
        self.out.extend_from_slice(b"\":");
    }

    fn str_field(&mut self, name: &str, value: &str) {
        self.key(name);
        crate::json::write_json_string(&mut self.out, value);
    }

    fn redacted_field(&mut self, name: &str, value: &str) {
        let shown = if value.is_empty() { "" } else { REDACTED };
        self.str_field(name, shown);
    }

    fn bool_field(&mut self, name: &str, value: bool) {
        self.key(name);
        self.out.extend_from_slice(if value {
            b"true".as_slice()
        } else {
            b"false".as_slice()
        });
    }

    fn u64_field(&mut self, name: &str, value: u64) {
        self.key(name);
        self.out.extend_from_slice(value.to_string().as_bytes());
    }

    fn f64_field(&mut self, name: &str, value: f64) {
        self.key(name);
        // Rust Display matches Go encoding/json for finite floats (integral
        // values render without a trailing `.0`). JSON has no NaN/Infinity —
        // emit null, same convention as `crate::json::push_f64_one_decimal`.
        if value.is_finite() {
            self.out.extend_from_slice(value.to_string().as_bytes());
        } else {
            self.out.extend_from_slice(b"null");
        }
    }

    fn str_list(&mut self, name: &str, values: &[String]) {
        self.key(name);
        self.out.push(b'[');
        for (i, v) in values.iter().enumerate() {
            if i > 0 {
                self.out.push(b',');
            }
            crate::json::write_json_string(&mut self.out, v);
        }
        self.out.push(b']');
    }

    fn finish(mut self) -> Vec<u8> {
        self.out.push(b'}');
        self.out
    }
}

pub fn parse_args(config: &mut Config, args: &[String]) -> Result<(), ConfigErr> {
    let mut i = 1; // skip program name (args[0])

    while i < args.len() {
        let arg = &args[i];

        // Meta flags: handled before any value-flag logic so that e.g.
        // `--help` is not mistaken for a value flag needing an argument.
        if arg == "--help" || arg == "-h" {
            println!("{}", help_text());
            std::process::exit(0);
        }
        if arg == "--version" || arg == "-V" {
            println!("{}", version_text());
            std::process::exit(0);
        }

        // -- terminates flag parsing
        if arg == "--" {
            break;
        }

        // --flag=value form
        if arg.starts_with("--") && arg.contains('=') {
            let eq = arg.find('=').unwrap();
            let flag = &arg[2..eq];
            let val = &arg[eq + 1..];
            apply_long_flag(config, flag, Some(val))?;
            i += 1;
            continue;
        }

        // --flag (boolean or expects next arg)
        if let Some(flag) = arg.strip_prefix("--") {
            if is_bool_flag(flag) {
                // Boolean: --flag without value → true
                apply_long_flag(config, flag, None)?;
            } else {
                // Value flag: consume next arg
                i += 1;
                if i >= args.len() {
                    return Err(ConfigErr::MissingValue(format!("--{}", flag)));
                }
                apply_long_flag(config, flag, Some(&args[i]))?;
            }
            i += 1;
            continue;
        }

        // -f value (single-letter short flags)
        if arg.starts_with('-') && arg.len() == 2 && &arg[1..2] != "-" {
            let short = &arg[1..2];
            i += 1;
            if i >= args.len() {
                return Err(ConfigErr::MissingValue(format!("-{}", short)));
            }
            apply_short_flag(config, short, &args[i])?;
            i += 1;
            continue;
        }

        // Unrecognized: skip silently (matches Go UnknownFlags = true)
        i += 1;
    }

    Ok(())
}

/// Dispatch a long flag name (e.g. "endpoint", "disable-web-ssh") with an optional value.
fn apply_long_flag(config: &mut Config, name: &str, val: Option<&str>) -> Result<(), ConfigErr> {
    match name {
        // -- Required strings
        "endpoint" => config.endpoint = require_val("--endpoint", val)?.to_string(),
        "token" => config.token = require_val("--token", val)?.to_string(),

        // -- f64
        "interval" => config.interval = parse_f64("--interval", require_val("--interval", val)?)?,

        // -- u64
        "info-report-interval" => {
            config.info_report_interval = parse_u64(
                "--info-report-interval",
                require_val("--info-report-interval", val)?,
            )?
        }
        "reconnect-interval" => {
            config.reconnect_interval = parse_u64(
                "--reconnect-interval",
                require_val("--reconnect-interval", val)?,
            )?
        }
        "max-retries" => {
            config.max_retries = parse_u64("--max-retries", require_val("--max-retries", val)?)?
        }

        // -- u8
        "protocol-version" => {
            config.protocol_version = parse_u8(
                "--protocol-version",
                require_val("--protocol-version", val)?,
            )?
        }
        "month-rotate" => {
            config.month_rotate = parse_u8("--month-rotate", require_val("--month-rotate", val)?)?
        }

        // -- Bool flags (--flag → true, --flag=value → parsed)
        "disable-web-ssh" => config.disable_web_ssh = parse_bool_opt("--disable-web-ssh", val)?,
        "disable-exec" => config.disable_exec = parse_bool_opt("--disable-exec", val)?,
        "disable-auto-update" => {
            config.disable_auto_update = parse_bool_opt("--disable-auto-update", val)?
        }
        "disable-compression" => {
            config.disable_compression = parse_bool_opt("--disable-compression", val)?
        }
        "http-only" => config.http_only = parse_bool_opt("--http-only", val)?,
        "gpu" => config.enable_gpu = parse_bool_opt("--gpu", val)?,
        "ignore-unsafe-cert" => {
            config.ignore_unsafe_cert = parse_bool_opt("--ignore-unsafe-cert", val)?
        }
        "debug-log" => config.debug_log = parse_bool_opt("--debug-log", val)?,
        "show-warning" => config.show_warning = parse_bool_opt("--show-warning", val)?,
        "get-ip-addr-from-nic" => {
            config.get_ip_addr_from_nic = parse_bool_opt("--get-ip-addr-from-nic", val)?
        }
        "memory-include-cache" => {
            config.memory_include_cache = parse_bool_opt("--memory-include-cache", val)?
        }
        "memory-report-raw-used" | "memory-exclude-bcf" => {
            config.memory_report_raw_used = parse_bool_opt("--memory-report-raw-used", val)?
        }

        // -- Strings with defaults
        "prefer-ip-version" => {
            config.prefer_ip_version = require_val("--prefer-ip-version", val)?.to_string()
        }
        "custom-ipv4" => config.custom_ipv4 = require_val("--custom-ipv4", val)?.to_string(),
        "custom-ipv6" => config.custom_ipv6 = require_val("--custom-ipv6", val)?.to_string(),
        "auto-discovery" => {
            config.auto_discovery_key = require_val("--auto-discovery", val)?.to_string()
        }
        "host-proc" => config.host_proc = require_val("--host-proc", val)?.to_string(),
        "config" => config.config_file = require_val("--config", val)?.to_string(),

        // -- Vec<String> fields (comma-separated)
        "custom-dns" => config.custom_dns = split_comma(require_val("--custom-dns", val)?),
        "include-nics" => config.include_nics = split_comma(require_val("--include-nics", val)?),
        "exclude-nics" => config.exclude_nics = split_comma(require_val("--exclude-nics", val)?),

        // -- Vec<String> fields (semicolon-separated — matching Go)
        "include-mountpoints" | "include-mountpoint" => {
            config.include_mountpoints = split_semicolon(require_val(name, val)?)
        }
        "exclude-mountpoints" | "exclude-mountpoint" => {
            config.exclude_mountpoints = split_semicolon(require_val(name, val)?)
        }

        // Unknown flags: silently ignored (Go UnknownFlags = true)
        _ => {}
    }
    Ok(())
}

/// Dispatch a short flag character (e.g. "e", "t", "i").
fn apply_short_flag(config: &mut Config, short: &str, val: &str) -> Result<(), ConfigErr> {
    match short {
        "e" => config.endpoint = val.to_string(),
        "t" => config.token = val.to_string(),
        "i" => config.interval = parse_f64("-i", val)?,
        "u" => config.ignore_unsafe_cert = parse_bool("-u", val)?,
        "r" => config.max_retries = parse_u64("-r", val)?,
        "c" => config.reconnect_interval = parse_u64("-c", val)?,
        _ => {} // unknown short flag: silently ignored
    }
    Ok(())
}

/// Returns true if the flag name corresponds to a boolean field (no value required).
fn is_bool_flag(name: &str) -> bool {
    matches!(
        name,
        "disable-web-ssh"
            | "disable-exec"
            | "disable-auto-update"
            | "disable-compression"
            | "http-only"
            | "gpu"
            | "ignore-unsafe-cert"
            | "debug-log"
            | "show-warning"
            | "get-ip-addr-from-nic"
            | "memory-include-cache"
            | "memory-report-raw-used"
            | "memory-exclude-bcf"
    )
}

// ============================================================================
// load_env — read AGENT_* environment variables into Config
// ============================================================================
//
// Env var names match the Go `env` struct tags exactly.
// Invalid numeric/bool values are silently ignored (matching Go behavior).

pub fn load_env(config: &mut Config) {
    // Required strings
    if let Ok(v) = env::var("AGENT_ENDPOINT")
        && !v.is_empty()
    {
        config.endpoint = v;
    }
    if let Ok(v) = env::var("AGENT_TOKEN")
        && !v.is_empty()
    {
        config.token = v;
    }

    // f64
    if let Ok(v) = env::var("AGENT_INTERVAL")
        && let Ok(n) = f64::from_str(&v)
    {
        config.interval = n;
    }

    // u64
    if let Ok(v) = env::var("AGENT_INFO_REPORT_INTERVAL")
        && let Ok(n) = u64::from_str(&v)
    {
        config.info_report_interval = n;
    }
    if let Ok(v) = env::var("AGENT_RECONNECT_INTERVAL")
        && let Ok(n) = u64::from_str(&v)
    {
        config.reconnect_interval = n;
    }
    if let Ok(v) = env::var("AGENT_MAX_RETRIES")
        && let Ok(n) = u64::from_str(&v)
    {
        config.max_retries = n;
    }

    // u8
    if let Ok(v) = env::var("AGENT_PROTOCOL_VERSION") {
        // Invalid explicit versions must reach validation, not silently use 2.
        config.protocol_version = u8::from_str(&v).unwrap_or(0);
    }
    if let Ok(v) = env::var("AGENT_MONTH_ROTATE")
        && let Ok(n) = u8::from_str(&v)
    {
        config.month_rotate = n;
    }

    // Booleans (accept true/false/1/0/yes/no/on/off)
    if let Ok(v) = env::var("AGENT_DISABLE_WEB_SSH")
        && let Ok(b) = parse_bool("AGENT_DISABLE_WEB_SSH", &v)
    {
        config.disable_web_ssh = b;
    }
    if let Ok(v) = env::var("AGENT_DISABLE_EXEC")
        && let Ok(b) = parse_bool("AGENT_DISABLE_EXEC", &v)
    {
        config.disable_exec = b;
    }
    if let Ok(v) = env::var("AGENT_DISABLE_AUTO_UPDATE")
        && let Ok(b) = parse_bool("AGENT_DISABLE_AUTO_UPDATE", &v)
    {
        config.disable_auto_update = b;
    }
    if let Ok(v) = env::var("AGENT_DISABLE_COMPRESSION")
        && let Ok(b) = parse_bool("AGENT_DISABLE_COMPRESSION", &v)
    {
        config.disable_compression = b;
    }
    if let Ok(v) = env::var("AGENT_HTTP_ONLY")
        && let Ok(b) = parse_bool("AGENT_HTTP_ONLY", &v)
    {
        config.http_only = b;
    }
    if let Ok(v) = env::var("AGENT_ENABLE_GPU")
        && let Ok(b) = parse_bool("AGENT_ENABLE_GPU", &v)
    {
        config.enable_gpu = b;
    }
    if let Ok(v) = env::var("AGENT_IGNORE_UNSAFE_CERT")
        && let Ok(b) = parse_bool("AGENT_IGNORE_UNSAFE_CERT", &v)
    {
        config.ignore_unsafe_cert = b;
    }
    if let Ok(v) = env::var("AGENT_DEBUG_LOG")
        && let Ok(b) = parse_bool("AGENT_DEBUG_LOG", &v)
    {
        config.debug_log = b;
    }
    if let Ok(v) = env::var("AGENT_SHOW_WARNING")
        && let Ok(b) = parse_bool("AGENT_SHOW_WARNING", &v)
    {
        config.show_warning = b;
    }
    if let Ok(v) = env::var("AGENT_GET_IP_ADDR_FROM_NIC")
        && let Ok(b) = parse_bool("AGENT_GET_IP_ADDR_FROM_NIC", &v)
    {
        config.get_ip_addr_from_nic = b;
    }
    if let Ok(v) = env::var("AGENT_MEMORY_INCLUDE_CACHE")
        && let Ok(b) = parse_bool("AGENT_MEMORY_INCLUDE_CACHE", &v)
    {
        config.memory_include_cache = b;
    }
    if let Ok(v) = env::var("AGENT_MEMORY_REPORT_RAW_USED")
        && let Ok(b) = parse_bool("AGENT_MEMORY_REPORT_RAW_USED", &v)
    {
        config.memory_report_raw_used = b;
    }
    // Deprecated: AGENT_MEMORY_MODE_AVAILABLE
    if let Ok(v) = env::var("AGENT_MEMORY_MODE_AVAILABLE")
        && let Ok(b) = parse_bool("AGENT_MEMORY_MODE_AVAILABLE", &v)
    {
        config.memory_mode_available = b;
    }

    // Strings
    if let Ok(v) = env::var("AGENT_PREFER_IP_VERSION")
        && !v.is_empty()
    {
        config.prefer_ip_version = v;
    }
    if let Ok(v) = env::var("AGENT_CUSTOM_IPV4")
        && !v.is_empty()
    {
        config.custom_ipv4 = v;
    }
    if let Ok(v) = env::var("AGENT_CUSTOM_IPV6")
        && !v.is_empty()
    {
        config.custom_ipv6 = v;
    }
    if let Ok(v) = env::var("AGENT_AUTO_DISCOVERY_KEY")
        && !v.is_empty()
    {
        config.auto_discovery_key = v;
    }
    if let Ok(v) = env::var("HOST_PROC")
        && !v.is_empty()
    {
        config.host_proc = v;
    }
    if let Ok(v) = env::var("AGENT_CONFIG_FILE")
        && !v.is_empty()
    {
        config.config_file = v;
    }

    // Vec<String> — comma-separated
    if let Ok(v) = env::var("AGENT_CUSTOM_DNS")
        && !v.is_empty()
    {
        config.custom_dns = split_comma(&v);
    }
    if let Ok(v) = env::var("AGENT_INCLUDE_NICS")
        && !v.is_empty()
    {
        config.include_nics = split_comma(&v);
    }
    if let Ok(v) = env::var("AGENT_EXCLUDE_NICS")
        && !v.is_empty()
    {
        config.exclude_nics = split_comma(&v);
    }

    // Vec<String> — semicolon-separated
    if let Ok(v) = env::var("AGENT_INCLUDE_MOUNTPOINTS")
        && !v.is_empty()
    {
        config.include_mountpoints = split_semicolon(&v);
    }
    if let Ok(v) = env::var("AGENT_EXCLUDE_MOUNTPOINTS")
        && !v.is_empty()
    {
        config.exclude_mountpoints = split_semicolon(&v);
    }
}

// ============================================================================
// Minimal hand-rolled JSON parser; serde is deliberately not a dependency.
// ============================================================================

#[derive(Debug, Clone)]
enum JsonValue {
    Str(String),
    Num(f64),
    Bool(bool),
    Array(Vec<JsonValue>),
    Null,
}

#[derive(Clone)]
enum Token {
    BraceOpen,
    BraceClose,
    BracketOpen,
    BracketClose,
    Colon,
    Comma,
    Str(String),
    Num(f64),
    Boolean(bool),
    Null,
}

// Parser diagnostics must never reflect string/numeric values from a private config.
impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::BraceOpen => "'{'",
            Self::BraceClose => "'}'",
            Self::BracketOpen => "'['",
            Self::BracketClose => "']'",
            Self::Colon => "':'",
            Self::Comma => "','",
            Self::Str(_) => "string",
            Self::Num(_) => "number",
            Self::Boolean(_) => "boolean",
            Self::Null => "null",
        })
    }
}

/// Tokenize a JSON byte slice into a Vec<Token>.
fn tokenize(input: &[u8]) -> Result<Vec<Token>, ConfigErr> {
    let mut tokens: Vec<Token> = Vec::new();
    let mut pos: usize = 0;
    let len = input.len();

    while pos < len {
        let ch = input[pos] as char;

        // Whitespace
        if ch.is_ascii_whitespace() {
            pos += 1;
            continue;
        }

        match ch {
            '{' => {
                tokens.push(Token::BraceOpen);
                pos += 1;
            }
            '}' => {
                tokens.push(Token::BraceClose);
                pos += 1;
            }
            '[' => {
                tokens.push(Token::BracketOpen);
                pos += 1;
            }
            ']' => {
                tokens.push(Token::BracketClose);
                pos += 1;
            }
            ':' => {
                tokens.push(Token::Colon);
                pos += 1;
            }
            ',' => {
                tokens.push(Token::Comma);
                pos += 1;
            }
            '"' => {
                let (s, next) = tokenize_string(input, pos)?;
                tokens.push(Token::Str(s));
                pos = next;
            }
            '-' | '0'..='9' => {
                let (n, next) = tokenize_number(input, pos)?;
                tokens.push(Token::Num(n));
                pos = next;
            }
            't' => {
                if pos + 4 <= len && &input[pos..pos + 4] == b"true" {
                    tokens.push(Token::Boolean(true));
                    pos += 4;
                } else {
                    return Err(ConfigErr::JsonError(format!(
                        "unexpected character at position {}: expected 'true'",
                        pos
                    )));
                }
            }
            'f' => {
                if pos + 5 <= len && &input[pos..pos + 5] == b"false" {
                    tokens.push(Token::Boolean(false));
                    pos += 5;
                } else {
                    return Err(ConfigErr::JsonError(format!(
                        "unexpected character at position {}: expected 'false'",
                        pos
                    )));
                }
            }
            'n' => {
                if pos + 4 <= len && &input[pos..pos + 4] == b"null" {
                    tokens.push(Token::Null);
                    pos += 4;
                } else {
                    return Err(ConfigErr::JsonError(format!(
                        "unexpected character at position {}: expected 'null'",
                        pos
                    )));
                }
            }
            _ => {
                return Err(ConfigErr::JsonError(format!(
                    "unexpected character '{}' at position {}",
                    ch, pos
                )));
            }
        }
    }

    Ok(tokens)
}

/// Tokenize a JSON string literal starting at `pos` (pointing to the opening '"').
/// Returns the decoded string and the position after the closing '"'.
fn tokenize_string(input: &[u8], pos: usize) -> Result<(String, usize), ConfigErr> {
    let end = crate::json::skip_value(input, pos);
    let value = crate::json::decode_json_string(&input[pos..end])
        .ok_or_else(|| ConfigErr::JsonError("invalid JSON string".to_string()))?;
    Ok((value, end))
}

/// Tokenize a JSON number starting at `pos`.
/// Returns the parsed f64 and the position after the last digit.
fn tokenize_number(input: &[u8], pos: usize) -> Result<(f64, usize), ConfigErr> {
    let mut i = pos;
    let len = input.len();

    // Optional leading minus
    if i < len && input[i] == b'-' {
        i += 1;
    }

    // Integer part
    if i >= len || !(input[i] as char).is_ascii_digit() {
        return Err(ConfigErr::JsonError(format!(
            "expected digit at position {}",
            i
        )));
    }
    while i < len && (input[i] as char).is_ascii_digit() {
        i += 1;
    }

    // Optional fraction
    if i < len && input[i] == b'.' {
        i += 1;
        if i >= len || !(input[i] as char).is_ascii_digit() {
            return Err(ConfigErr::JsonError(format!(
                "expected digit after decimal point at position {}",
                i
            )));
        }
        while i < len && (input[i] as char).is_ascii_digit() {
            i += 1;
        }
    }

    // Optional exponent
    if i < len && (input[i] == b'e' || input[i] == b'E') {
        i += 1;
        if i < len && (input[i] == b'+' || input[i] == b'-') {
            i += 1;
        }
        if i >= len || !(input[i] as char).is_ascii_digit() {
            return Err(ConfigErr::JsonError(format!(
                "expected digit in exponent at position {}",
                i
            )));
        }
        while i < len && (input[i] as char).is_ascii_digit() {
            i += 1;
        }
    }

    let num_str = std::str::from_utf8(&input[pos..i])
        .map_err(|_| ConfigErr::JsonError("invalid UTF-8 in number".to_string()))?;
    let n = f64::from_str(num_str)
        .map_err(|_| ConfigErr::JsonError(format!("invalid number: {}", num_str)))?;

    Ok((n, i))
}

/// Recursive-descent parser over a token slice.
struct Parser {
    tokens: Vec<Token>,
    pos: usize,
}

impl Parser {
    fn new(tokens: Vec<Token>) -> Self {
        Self { tokens, pos: 0 }
    }

    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn advance(&mut self) -> Result<&Token, ConfigErr> {
        let tok = self
            .tokens
            .get(self.pos)
            .ok_or_else(|| ConfigErr::JsonError("unexpected end of JSON input".to_string()))?;
        self.pos += 1;
        Ok(tok)
    }

    fn expect(&mut self, expected: &Token) -> Result<(), ConfigErr> {
        let tok = self.advance()?;
        match (tok, expected) {
            (Token::BraceOpen, Token::BraceOpen) => Ok(()),
            (Token::BraceClose, Token::BraceClose) => Ok(()),
            (Token::BracketOpen, Token::BracketOpen) => Ok(()),
            (Token::BracketClose, Token::BracketClose) => Ok(()),
            (Token::Colon, Token::Colon) => Ok(()),
            (Token::Comma, Token::Comma) => Ok(()),
            (Token::Null, Token::Null) => Ok(()),
            _ => Err(ConfigErr::JsonError(format!(
                "expected {:?}, got {:?}",
                expected, tok
            ))),
        }
    }

    fn parse_value(&mut self) -> Result<JsonValue, ConfigErr> {
        match self.peek().cloned() {
            Some(Token::Str(s)) => {
                self.pos += 1;
                Ok(JsonValue::Str(s))
            }
            Some(Token::Num(n)) => {
                self.pos += 1;
                Ok(JsonValue::Num(n))
            }
            Some(Token::Boolean(b)) => {
                self.pos += 1;
                Ok(JsonValue::Bool(b))
            }
            Some(Token::Null) => {
                self.pos += 1;
                Ok(JsonValue::Null)
            }
            Some(Token::BraceOpen) => {
                // Configuration fields are flat; nested objects are not string values.
                self.parse_object()?;
                Ok(JsonValue::Null)
            }
            Some(Token::BracketOpen) => {
                let arr = self.parse_array()?;
                Ok(JsonValue::Array(arr))
            }
            None => Err(ConfigErr::JsonError("unexpected end of input".to_string())),
            _ => Err(ConfigErr::JsonError(format!(
                "unexpected token: {:?}",
                self.peek()
            ))),
        }
    }

    fn parse_object(&mut self) -> Result<std::collections::HashMap<String, JsonValue>, ConfigErr> {
        let mut map = std::collections::HashMap::new();

        self.expect(&Token::BraceOpen)?;

        // Empty object
        if matches!(self.peek(), Some(Token::BraceClose)) {
            self.pos += 1;
            return Ok(map);
        }

        loop {
            // Key must be a string
            let key = match self.advance()? {
                Token::Str(s) => s.clone(),
                other => {
                    return Err(ConfigErr::JsonError(format!(
                        "expected string key, got {:?}",
                        other
                    )));
                }
            };

            self.expect(&Token::Colon)?;

            let value = self.parse_value()?;
            map.insert(key, value);

            match self.peek() {
                Some(Token::Comma) => {
                    self.pos += 1;
                }
                Some(Token::BraceClose) => {
                    self.pos += 1;
                    return Ok(map);
                }
                other => {
                    return Err(ConfigErr::JsonError(format!(
                        "expected ',' or '}}', got {:?}",
                        other
                    )));
                }
            }
        }
    }

    fn parse_array(&mut self) -> Result<Vec<JsonValue>, ConfigErr> {
        let mut arr: Vec<JsonValue> = Vec::new();

        self.expect(&Token::BracketOpen)?;

        // Empty array
        if matches!(self.peek(), Some(Token::BracketClose)) {
            self.pos += 1;
            return Ok(arr);
        }

        loop {
            let value = self.parse_value()?;
            arr.push(value);

            match self.peek() {
                Some(Token::Comma) => {
                    self.pos += 1;
                }
                Some(Token::BracketClose) => {
                    self.pos += 1;
                    return Ok(arr);
                }
                other => {
                    return Err(ConfigErr::JsonError(format!(
                        "expected ',' or ']', got {:?}",
                        other
                    )));
                }
            }
        }
    }
}

// ============================================================================
// load_json_config — read and apply a JSON config file
// ============================================================================

const MAX_CONFIG_BYTES: usize = 1024 * 1024;

pub fn load_json_config(config: &mut Config, path: &str) -> Result<(), ConfigErr> {
    let read_error = |e: std::io::Error| ConfigErr::FileReadError {
        path: path.to_string(),
        error: e.to_string(),
    };
    let mut bytes = Vec::new();
    fs::File::open(path)
        .map_err(read_error)?
        .take((MAX_CONFIG_BYTES + 1) as u64)
        .read_to_end(&mut bytes)
        .map_err(read_error)?;
    apply_json_bytes(config, &bytes)
}

fn apply_json_bytes(config: &mut Config, bytes: &[u8]) -> Result<(), ConfigErr> {
    if bytes.len() > MAX_CONFIG_BYTES {
        return Err(ConfigErr::JsonError("config exceeds 1 MiB".to_string()));
    }
    // Validate before recursive typed parsing: bounded nesting, no duplicate
    // settings or trailing data, and no plaintext values in malformed errors.
    if !crate::json::is_valid_object(bytes) {
        return Err(ConfigErr::JsonError(
            "invalid JSON configuration object".to_string(),
        ));
    }
    let tokens = tokenize(bytes)?;
    let mut parser = Parser::new(tokens);
    let map = parser.parse_object()?;

    apply_json_map(config, &map);
    Ok(())
}

/// Extract fields from a parsed JSON object map into Config.
/// Missing fields keep their current value. Invalid types are silently ignored.
fn apply_json_map(config: &mut Config, map: &std::collections::HashMap<String, JsonValue>) {
    // Helper closures
    let get_str = |key: &str| -> Option<&str> {
        match map.get(key) {
            Some(JsonValue::Str(s)) => Some(s.as_str()),
            _ => None,
        }
    };
    let get_f64 = |key: &str| -> Option<f64> {
        match map.get(key) {
            Some(JsonValue::Num(n)) => Some(*n),
            _ => None,
        }
    };
    let get_bool = |key: &str| -> Option<bool> {
        match map.get(key) {
            Some(JsonValue::Bool(b)) => Some(*b),
            _ => None,
        }
    };
    let get_str_vec_comma = |key: &str| -> Option<Vec<String>> {
        match map.get(key) {
            Some(JsonValue::Str(s)) => Some(split_comma(s)),
            Some(JsonValue::Array(arr)) => {
                let v: Vec<String> = arr
                    .iter()
                    .filter_map(|jv| match jv {
                        JsonValue::Str(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect();
                if v.is_empty() && !arr.is_empty() {
                    None
                } else {
                    Some(v)
                }
            }
            _ => None,
        }
    };
    let get_str_vec_semicolon = |key: &str| -> Option<Vec<String>> {
        match map.get(key) {
            Some(JsonValue::Str(s)) => Some(split_semicolon(s)),
            Some(JsonValue::Array(arr)) => {
                let v: Vec<String> = arr
                    .iter()
                    .filter_map(|jv| match jv {
                        JsonValue::Str(s) => Some(s.clone()),
                        _ => None,
                    })
                    .collect();
                if v.is_empty() && !arr.is_empty() {
                    None
                } else {
                    Some(v)
                }
            }
            _ => None,
        }
    };

    // Apply each field (JSON keys match Go `json` struct tags)

    if let Some(v) = get_str("endpoint") {
        config.endpoint = v.to_string();
    }
    if let Some(v) = get_str("token") {
        config.token = v.to_string();
    }

    if let Some(v) = get_f64("interval") {
        config.interval = v;
    }
    if let Some(v) = get_f64("info_report_interval") {
        config.info_report_interval = v as u64;
    }
    if let Some(v) = get_f64("reconnect_interval") {
        config.reconnect_interval = v as u64;
    }
    if let Some(v) = get_f64("max_retries") {
        config.max_retries = v as u64;
    }
    if map.contains_key("protocol_version") {
        // Do not truncate 2.5 to 2 or ignore a wrong-typed explicit version.
        config.protocol_version = match get_f64("protocol_version") {
            Some(2.0) => 2,
            Some(1.0) => 1,
            _ => 0,
        };
    }
    if let Some(v) = get_f64("month_rotate") {
        config.month_rotate = v as u8;
    }

    if let Some(v) = get_bool("disable_web_ssh") {
        config.disable_web_ssh = v;
    }
    // Independent exec gate (default true). Do **not** silently follow
    // disable_web_ssh — opening WebSSH must not imply remote exec.
    if let Some(v) = get_bool("disable_exec") {
        config.disable_exec = v;
    }
    if let Some(v) = get_bool("disable_auto_update") {
        config.disable_auto_update = v;
    }
    if let Some(v) = get_bool("disable_compression") {
        config.disable_compression = v;
    }
    if let Some(v) = get_bool("http_only") {
        config.http_only = v;
    }
    if let Some(v) = get_bool("enable_gpu") {
        config.enable_gpu = v;
    }
    if let Some(v) = get_bool("ignore_unsafe_cert") {
        config.ignore_unsafe_cert = v;
    }
    if let Some(v) = get_bool("debug_log") {
        config.debug_log = v;
    }
    if let Some(v) = get_bool("show_warning") {
        config.show_warning = v;
    }
    if let Some(v) = get_bool("get_ip_addr_from_nic") {
        config.get_ip_addr_from_nic = v;
    }
    if let Some(v) = get_bool("memory_include_cache") {
        config.memory_include_cache = v;
    }
    if let Some(v) = get_bool("memory_report_raw_used") {
        config.memory_report_raw_used = v;
    }
    if let Some(v) = get_bool("memory_mode_available") {
        config.memory_mode_available = v;
    }

    if let Some(v) = get_str("prefer_ip_version") {
        config.prefer_ip_version = v.to_string();
    }
    if let Some(v) = get_str("custom_ipv4") {
        config.custom_ipv4 = v.to_string();
    }
    if let Some(v) = get_str("custom_ipv6") {
        config.custom_ipv6 = v.to_string();
    }
    if let Some(v) = get_str("auto_discovery_key") {
        config.auto_discovery_key = v.to_string();
    }
    if let Some(v) = get_str("host_proc") {
        config.host_proc = v.to_string();
    }
    if let Some(v) = get_str("config_file") {
        config.config_file = v.to_string();
    }

    if let Some(v) = get_str_vec_comma("custom_dns") {
        config.custom_dns = v;
    }
    if let Some(v) = get_str_vec_comma("include_nics") {
        config.include_nics = v;
    }
    if let Some(v) = get_str_vec_comma("exclude_nics") {
        config.exclude_nics = v;
    }
    if let Some(v) = get_str_vec_semicolon("include_mountpoints") {
        config.include_mountpoints = v;
    }
    if let Some(v) = get_str_vec_semicolon("exclude_mountpoints") {
        config.exclude_mountpoints = v;
    }
}

// ============================================================================
// validate — ensure required fields are non-empty
// ============================================================================
//
// Also checks prefer_ip_version is empty, "4", or "6" (matching Go).

pub fn validate(config: &Config) -> Result<(), ConfigErr> {
    if config.protocol_version != 2 {
        return Err(ConfigErr::Validation(format!(
            "protocol_version {} is no longer supported; set protocol_version to 2 (Komari >= 1.5)",
            config.protocol_version
        )));
    }
    if config.interval <= 0.0
        || std::time::Duration::try_from_secs_f64(config.interval)
            .ok()
            .filter(|d| !d.is_zero())
            .and_then(|d| std::time::Instant::now().checked_add(d))
            .is_none()
    {
        return Err(ConfigErr::Validation(
            "interval must be a finite positive duration supported by the platform".to_string(),
        ));
    }
    if config.endpoint.is_empty() {
        return Err(ConfigErr::Validation(
            "endpoint is required (set via --endpoint, AGENT_ENDPOINT, or JSON config)".to_string(),
        ));
    }
    if config.token.is_empty() && config.auto_discovery_key.is_empty() {
        return Err(ConfigErr::Validation(
            "token or auto_discovery_key is required".to_string(),
        ));
    }
    if !config.prefer_ip_version.is_empty()
        && config.prefer_ip_version != "4"
        && config.prefer_ip_version != "6"
    {
        return Err(ConfigErr::Validation(format!(
            "invalid prefer_ip_version '{}': expected empty, \"4\", or \"6\"",
            config.prefer_ip_version
        )));
    }
    Ok(())
}

// ============================================================================
// Tests
// ============================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_json_rejects_ambiguous_or_unbounded_input_without_disclosure() {
        let mut config = Config::default();
        for data in [
            r#"{"token" "synthetic-private-canary"}"#.to_string(),
            r#"{"token":"synthetic-private-canary"} trailing"#.to_string(),
            r#"{"token":"synthetic-private-canary","to\u006ben":"other"}"#.to_string(),
            format!(
                "{{\"token\":{}\"synthetic-private-canary\"{}}}",
                "[".repeat(40),
                "]".repeat(40)
            ),
            " ".repeat(MAX_CONFIG_BYTES + 1),
        ] {
            let error = apply_json_bytes(&mut config, data.as_bytes()).unwrap_err();
            assert!(!error.to_string().contains("synthetic-private-canary"));
            assert!(!format!("{error:?}").contains("synthetic-private-canary"));
            assert!(config.token.is_empty());
        }
        let tokens = tokenize(br#"{"token" "synthetic-private-canary"}"#).unwrap();
        let error = Parser::new(tokens).parse_object().unwrap_err();
        assert!(!error.to_string().contains("synthetic-private-canary"));
    }

    #[test]
    fn config_json_preserves_utf8_surrogates_and_flat_field_types() {
        let mut config = Config::default();
        apply_json_bytes(
            &mut config,
            r#"{"token":"合成\uD83D\uDE80","include_nics":["以太网?"]}"#.as_bytes(),
        )
        .unwrap();
        assert_eq!(config.token, "合成🚀");
        assert_eq!(config.include_nics, ["以太网?"]);
        apply_json_bytes(&mut config, br#"{"token":{"not":"a token string"}}"#).unwrap();
        assert_eq!(config.token, "合成🚀");
    }

    fn args_vec(args: &[&str]) -> Vec<String> {
        std::iter::once("komari-agent-rs")
            .chain(args.iter().copied())
            .map(String::from)
            .collect()
    }

    #[test]
    fn startup_config_snapshot_redacts_secrets() {
        let mut c = Config::default();
        c.endpoint = "https://status.example.com".to_string();
        c.token = "supersecret-token".to_string();
        c.auto_discovery_key = "discovery-secret".to_string();
        c.interval = 2.5;
        c.include_nics = vec!["eth0".to_string(), "enp0s6".to_string()];
        let s = String::from_utf8(c.startup_config_json()).unwrap();
        // Secrets: set -> marker, never the plaintext.
        assert!(s.contains("\"token\":\"[REDACTED]\""));
        assert!(s.contains("\"auto_discovery_key\":\"[REDACTED]\""));
        assert!(!s.contains("supersecret-token"));
        assert!(!s.contains("discovery-secret"));
        // Posture fields survive verbatim.
        assert!(s.contains("\"endpoint\":\"https://status.example.com\""));
        assert!(s.contains("\"interval\":2.5"));
        assert!(s.contains("\"include_nics\":[\"eth0\",\"enp0s6\"]"));
        assert!(s.contains("\"http_only\":false"));
        assert!(s.contains("\"disable_auto_update\":true"));
        // Build stamps.
        assert!(s.contains(&format!("\"version\":\"{}\"", env!("CARGO_PKG_VERSION"))));
        assert!(s.contains("\"features\":"));
    }

    #[test]
    fn startup_config_snapshot_keeps_empty_secrets_empty() {
        // Set/unset state stays auditable: empty secrets are "" (not the
        // redaction marker), so the admin can tell "no token configured"
        // apart from "token configured but hidden".
        let c = Config::default();
        let s = String::from_utf8(c.startup_config_json()).unwrap();
        assert!(s.contains("\"token\":\"\""));
        assert!(s.contains("\"auto_discovery_key\":\"\""));
    }

    #[test]
    fn startup_config_snapshot_escapes_strings() {
        let mut c = Config::default();
        c.endpoint = "https://ex\"ample\n.com".to_string();
        let s = String::from_utf8(c.startup_config_json()).unwrap();
        assert!(s.contains("\"endpoint\":\"https://ex\\\"ample\\n.com\""));
    }
    #[test]
    fn help_text_lists_key_flags() {
        // Every user-facing flag must be discoverable from --help. This guards
        // against adding a flag in apply_long_flag but forgetting help_text().
        let h = help_text();
        for flag in [
            "--endpoint",
            "--token",
            "--config",
            "--interval",
            "--http-only",
            "--protocol-version",
            "--custom-dns",
            "--prefer-ip-version",
            "--gpu",
            "--disable-auto-update",
            "--disable-web-ssh",
            "--disable-exec",
            "--disable-compression",
            "--memory-include-cache",
            "--month-rotate",
            "--ignore-unsafe-cert",
            "--include-nics",
            "--exclude-nics",
            "--include-mountpoints",
            "-h, --help",
            "-V, --version",
            "AGENT_",
        ] {
            assert!(h.contains(flag), "help_text() missing {}", flag);
        }
    }

    #[test]
    fn version_text_has_package_version() {
        assert!(version_text().contains(env!("CARGO_PKG_VERSION")));
    }

    #[test]
    fn test_defaults() {
        let c = Config::default();
        assert_eq!(c.interval, 3.0);
        assert_eq!(c.info_report_interval, 5);
        assert_eq!(c.reconnect_interval, 5);
        assert_eq!(c.max_retries, 10);
        assert!(c.disable_web_ssh);
        assert!(c.disable_auto_update);
        assert!(!c.disable_compression);
        assert!(!c.enable_gpu);
        assert!(!c.ignore_unsafe_cert);
        assert!(!c.debug_log);
        assert_eq!(c.protocol_version, 2);
        assert_eq!(c.month_rotate, 0);
        assert!(c.custom_dns.is_empty());
        assert!(c.include_nics.is_empty());
        assert!(c.exclude_nics.is_empty());
        assert!(c.include_mountpoints.is_empty());
        assert!(c.exclude_mountpoints.is_empty());
    }

    #[test]
    fn test_parse_endpoint_and_token() {
        let mut c = Config::default();
        let args = args_vec(&["--endpoint", "https://example.com", "--token", "secret123"]);
        parse_args(&mut c, &args).unwrap();
        assert_eq!(c.endpoint, "https://example.com");
        assert_eq!(c.token, "secret123");
    }

    #[test]
    fn test_parse_equals_form() {
        let mut c = Config::default();
        let args = args_vec(&["--endpoint=https://foo.com", "--token=abc"]);
        parse_args(&mut c, &args).unwrap();
        assert_eq!(c.endpoint, "https://foo.com");
        assert_eq!(c.token, "abc");
    }

    #[test]
    fn test_parse_short_flags() {
        let mut c = Config::default();
        let args = args_vec(&[
            "-e",
            "https://e.com",
            "-t",
            "tok",
            "-i",
            "2.5",
            "-u",
            "true",
            "-r",
            "5",
            "-c",
            "10",
        ]);
        parse_args(&mut c, &args).unwrap();
        assert_eq!(c.endpoint, "https://e.com");
        assert_eq!(c.token, "tok");
        assert_eq!(c.interval, 2.5);
        assert!(c.ignore_unsafe_cert);
        assert_eq!(c.max_retries, 5);
        assert_eq!(c.reconnect_interval, 10);
    }

    #[test]
    fn test_parse_bool_flags() {
        let mut c = Config::default();
        // disable-web-ssh defaults to true; --disable-web-ssh without value → true
        // gpu defaults to false; --gpu without value → true
        let args = args_vec(&[
            "--endpoint",
            "x",
            "--token",
            "x",
            "--gpu",
            "--debug-log",
            "--disable-compression=true",
            "--disable-web-ssh=false",
        ]);
        parse_args(&mut c, &args).unwrap();
        assert!(c.enable_gpu);
        assert!(c.debug_log);
        assert!(c.disable_compression);
        assert!(!c.disable_web_ssh); // explicitly set to false
    }

    #[test]
    fn test_parse_vec_fields() {
        let mut c = Config::default();
        let args = args_vec(&[
            "--endpoint",
            "x",
            "--token",
            "x",
            "--custom-dns",
            "8.8.8.8,1.1.1.1",
            "--include-nics",
            "eth0, eth1",
            "--include-mountpoints",
            "/mnt/data;/mnt/backup",
        ]);
        parse_args(&mut c, &args).unwrap();
        assert_eq!(c.custom_dns, vec!["8.8.8.8", "1.1.1.1"]);
        assert_eq!(c.include_nics, vec!["eth0", "eth1"]);
        assert_eq!(c.include_mountpoints, vec!["/mnt/data", "/mnt/backup"]);
    }

    #[test]
    fn test_validate_missing_endpoint() {
        let c = Config::default();
        let err = validate(&c).unwrap_err();
        assert!(matches!(err, ConfigErr::Validation(_)));
        let msg = err.to_string();
        assert!(msg.contains("endpoint"));
    }

    #[test]
    fn test_validate_missing_token() {
        let mut c = Config::default();
        c.endpoint = "https://x.com".to_string();
        let err = validate(&c).unwrap_err();
        let msg = err.to_string();
        assert!(msg.contains("token"));
    }

    #[test]
    fn test_validate_ok() {
        let mut c = Config::default();
        c.endpoint = "https://x.com".to_string();
        c.token = "secret".to_string();
        assert!(validate(&c).is_ok());
    }

    #[test]
    fn test_validate_requires_v2_for_cli_and_json_config() {
        for raw in ["0", "1", "3", "255"] {
            let mut c = Config::default();
            c.endpoint = "https://example.com".into();
            c.token = "test-token".into();
            parse_args(&mut c, &args_vec(&["--protocol-version", raw])).unwrap();
            let err = validate(&c).unwrap_err().to_string();
            assert!(err.contains("protocol_version"));
            assert!(err.contains("set protocol_version to 2"));
        }
        for raw in ["0", "1", "3", "2.5", "258", "\"2\"", "null"] {
            let bytes = format!("{{\"protocol_version\":{raw}}}");
            let mut parser = Parser::new(tokenize(bytes.as_bytes()).unwrap());
            let mut c = Config::default();
            apply_json_map(&mut c, &parser.parse_object().unwrap());
            assert_ne!(c.protocol_version, 2, "must not silently accept {raw}");
        }
        let mut parser = Parser::new(tokenize(br#"{"protocol_version":2}"#).unwrap());
        let mut c = Config::default();
        apply_json_map(&mut c, &parser.parse_object().unwrap());
        assert_eq!(c.protocol_version, 2);
    }

    #[test]
    fn test_validate_report_interval_cannot_panic_or_busy_loop() {
        let mut c = Config::default();
        c.endpoint = "https://example.com".into();
        c.token = "test-token".into();
        for interval in [0.0, -1.0, f64::NAN, f64::INFINITY, f64::MAX, 1e-30] {
            c.interval = interval;
            assert!(validate(&c).unwrap_err().to_string().contains("interval"));
        }
        // Large, valid intervals remain supported; control polling is separate.
        c.interval = 300.0;
        assert!(validate(&c).is_ok());
    }

    #[test]
    fn test_validate_prefer_ip_version() {
        let mut c = Config::default();
        c.endpoint = "x".to_string();
        c.token = "x".to_string();
        c.prefer_ip_version = "5".to_string();
        assert!(validate(&c).is_err());

        c.prefer_ip_version = "4".to_string();
        assert!(validate(&c).is_ok());

        c.prefer_ip_version = "6".to_string();
        assert!(validate(&c).is_ok());

        c.prefer_ip_version = "".to_string();
        assert!(validate(&c).is_ok());
    }

    #[test]
    fn test_parse_bool_helper() {
        assert_eq!(parse_bool("test", "true").unwrap(), true);
        assert_eq!(parse_bool("test", "false").unwrap(), false);
        assert_eq!(parse_bool("test", "1").unwrap(), true);
        assert_eq!(parse_bool("test", "0").unwrap(), false);
        assert_eq!(parse_bool("test", "yes").unwrap(), true);
        assert_eq!(parse_bool("test", "no").unwrap(), false);
        assert_eq!(parse_bool("test", "on").unwrap(), true);
        assert_eq!(parse_bool("test", "off").unwrap(), false);
        assert_eq!(parse_bool("test", "TRUE").unwrap(), true);
        assert!(parse_bool("test", "maybe").is_err());
    }

    #[test]
    fn test_load_env() {
        // Safety: unset these vars before test, restore after
        let saved_endpoint = env::var("AGENT_ENDPOINT").ok();
        let saved_token = env::var("AGENT_TOKEN").ok();
        let saved_gpu = env::var("AGENT_ENABLE_GPU").ok();
        let saved_interval = env::var("AGENT_INTERVAL").ok();
        let saved_dns = env::var("AGENT_CUSTOM_DNS").ok();
        let saved_mounts = env::var("AGENT_INCLUDE_MOUNTPOINTS").ok();

        unsafe {
            env::set_var("AGENT_ENDPOINT", "https://env.example.com");
            env::set_var("AGENT_TOKEN", "env-token");
            env::set_var("AGENT_ENABLE_GPU", "true");
            env::set_var("AGENT_INTERVAL", "3.5");
            env::set_var("AGENT_CUSTOM_DNS", "8.8.8.8,1.1.1.1");
            env::set_var("AGENT_INCLUDE_MOUNTPOINTS", "/a;/b");
        }

        let mut c = Config::default();
        load_env(&mut c);

        assert_eq!(c.endpoint, "https://env.example.com");
        assert_eq!(c.token, "env-token");
        assert!(c.enable_gpu);
        assert_eq!(c.interval, 3.5);
        assert_eq!(c.custom_dns, vec!["8.8.8.8", "1.1.1.1"]);
        assert_eq!(c.include_mountpoints, vec!["/a", "/b"]);

        // Restore
        fn restore(key: &str, saved: Option<String>) {
            unsafe {
                match saved {
                    Some(v) => env::set_var(key, v),
                    None => env::remove_var(key),
                }
            }
        }
        restore("AGENT_ENDPOINT", saved_endpoint);
        restore("AGENT_TOKEN", saved_token);
        restore("AGENT_ENABLE_GPU", saved_gpu);
        restore("AGENT_INTERVAL", saved_interval);
        restore("AGENT_CUSTOM_DNS", saved_dns);
        restore("AGENT_INCLUDE_MOUNTPOINTS", saved_mounts);
    }

    #[test]
    fn test_json_parse_simple() {
        let json = br#"{"endpoint": "https://j.example.com", "token": "json-token", "interval": 2.0, "enable_gpu": true, "max_retries": 5}"#;
        let tokens = tokenize(json).unwrap();
        let mut parser = Parser::new(tokens);
        let map = parser.parse_object().unwrap();

        let mut c = Config::default();
        apply_json_map(&mut c, &map);

        assert_eq!(c.endpoint, "https://j.example.com");
        assert_eq!(c.token, "json-token");
        assert_eq!(c.interval, 2.0);
        assert!(c.enable_gpu);
        assert_eq!(c.max_retries, 5);
    }

    #[test]
    fn test_json_parse_array_fields() {
        let json = br#"{"custom_dns": ["8.8.8.8", "1.1.1.1"], "include_nics": "eth0,eth1"}"#;
        let tokens = tokenize(json).unwrap();
        let mut parser = Parser::new(tokens);
        let map = parser.parse_object().unwrap();

        let mut c = Config::default();
        apply_json_map(&mut c, &map);

        assert_eq!(c.custom_dns, vec!["8.8.8.8", "1.1.1.1"]);
        assert_eq!(c.include_nics, vec!["eth0", "eth1"]);
    }

    #[test]
    fn test_parse_number_helpers() {
        assert_eq!(parse_f64("test", "1.5").unwrap(), 1.5);
        assert!(parse_f64("test", "abc").is_err());
        assert_eq!(parse_u64("test", "42").unwrap(), 42);
        assert!(parse_u64("test", "-1").is_err());
        assert!(parse_u64("test", "3.14").is_err());
        assert_eq!(parse_u8("test", "255").unwrap(), 255);
        assert!(parse_u8("test", "256").is_err());
    }
}
