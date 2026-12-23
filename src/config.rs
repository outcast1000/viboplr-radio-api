//! Every tunable comes from an environment variable (prefix `RADIO_`), with a default.

use std::env;
use std::str::FromStr;
use std::time::Duration;

#[derive(Clone, Debug)]
pub struct Config {
    pub bind: String,
    pub db_path: String,
    pub user_agent: String,
    pub rb_servers: Vec<String>,

    /// How many of Radio Browser's most clicked stations we monitor.
    pub top_n: usize,
    pub top_refresh: Duration,

    /// Tier 1: stations whose info changed recently.
    pub tier1_interval: Duration,
    /// Tier 2: stations whose info has not changed for `tier2_after`.
    pub tier2_interval: Duration,
    pub tier2_after: Duration,

    pub check_concurrency: usize,
    pub check_timeout: Duration,
    pub max_read_bytes: usize,
    pub allow_private_networks: bool,

    /// How long an on-demand result is served from cache.
    pub ondemand_cache: Duration,
    pub ondemand_global_per_min: u32,
    pub ondemand_per_ip_per_min: u32,
    /// How long a Radio Browser lookup for an unmonitored station is kept.
    pub station_info_ttl: Duration,

    pub rate_per_ip_per_min: u32,
    pub ban_after_rejects: u32,
    pub ban_window: Duration,
    pub ban_duration: Duration,
    /// Header carrying the real client IP (set by Cloudflare). Empty: use the TCP peer.
    pub client_ip_header: String,

    pub batch_max: usize,
    pub history_days: u32,
    pub checks_days: u32,
}

fn var<T: FromStr>(name: &str, default: T) -> T {
    match env::var(format!("RADIO_{name}")) {
        Ok(v) if !v.trim().is_empty() => v.trim().parse().unwrap_or_else(|_| {
            eprintln!("RADIO_{name}={v:?} is not valid, using the default");
            default
        }),
        _ => default,
    }
}

fn secs(name: &str, default: u64) -> Duration {
    Duration::from_secs(var(name, default))
}

impl Config {
    pub fn from_env() -> Self {
        let version = env!("CARGO_PKG_VERSION");
        Config {
            bind: var("BIND", "0.0.0.0:8080".to_string()),
            db_path: var("DB_PATH", "./data/radio.sqlite".to_string()),
            user_agent: var(
                "USER_AGENT",
                format!("ViboplrRadioAPI/{version} (+https://radio.viboplr.com)"),
            ),
            rb_servers: var(
                "RB_SERVERS",
                "https://de1.api.radio-browser.info,https://fi1.api.radio-browser.info,https://de2.api.radio-browser.info".to_string(),
            )
            .split(',')
            .map(|s| s.trim().trim_end_matches('/').to_string())
            .filter(|s| !s.is_empty())
            .collect(),
            top_n: var("TOP_N", 500),
            top_refresh: secs("TOP_REFRESH_S", 86_400),
            tier1_interval: secs("TIER1_INTERVAL_S", 180),
            tier2_interval: secs("TIER2_INTERVAL_S", 600),
            tier2_after: secs("TIER2_AFTER_S", 600),
            check_concurrency: var("CHECK_CONCURRENCY", 32),
            check_timeout: secs("CHECK_TIMEOUT_S", 10),
            max_read_bytes: var("MAX_READ_BYTES", 131_072),
            allow_private_networks: var("ALLOW_PRIVATE_NETWORKS", false),
            ondemand_cache: secs("ONDEMAND_CACHE_S", 180),
            ondemand_global_per_min: var("ONDEMAND_GLOBAL_PER_MIN", 30),
            ondemand_per_ip_per_min: var("ONDEMAND_PER_IP_PER_MIN", 5),
            station_info_ttl: secs("STATION_INFO_TTL_S", 86_400),
            rate_per_ip_per_min: var("RATE_PER_IP_PER_MIN", 60),
            ban_after_rejects: var("BAN_AFTER_REJECTS", 10),
            ban_window: secs("BAN_WINDOW_S", 300),
            ban_duration: secs("BAN_DURATION_S", 900),
            client_ip_header: var("CLIENT_IP_HEADER", "cf-connecting-ip".to_string())
                .to_ascii_lowercase(),
            batch_max: var("BATCH_MAX", 100),
            history_days: var("HISTORY_DAYS", 14),
            checks_days: var("CHECKS_DAYS", 7),
        }
    }
}
