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

    /// How many of Radio Browser's most clicked stations are candidates for
    /// monitoring. They are monitored in rank order while the expected checks
    /// fit in `check_budget_per_h`.
    pub top_n: usize,
    /// Expected scheduled checks per hour that monitoring may use; 0 = no
    /// limit (monitor every candidate).
    pub check_budget_per_h: u32,
    pub top_refresh: Duration,

    /// Tier 1: stations whose info changed recently.
    pub tier1_interval: Duration,
    /// Tier 2: stations whose info has not changed for `tier2_after`.
    pub tier2_interval: Duration,
    pub tier2_after: Duration,
    /// Tier 3: stations that gave no title for `tier3_after`, or failed
    /// `tier3_fails` checks in a row. Status only.
    pub tier3_interval: Duration,
    pub tier3_after: Duration,
    pub tier3_fails: u32,
    /// Read titles from stream platforms' metadata endpoints where they
    /// have one (Zeno.fm, Triton), instead of from the stream.
    pub platforms: bool,
    /// How often listener counts are read from stream servers' status
    /// pages (`listeners.rs`); 0 = never.
    pub listeners_interval: Duration,

    pub check_concurrency: usize,
    pub check_timeout: Duration,
    pub max_read_bytes: usize,
    pub allow_private_networks: bool,
    /// SO_RCVBUF for stream checks in bytes; 0 = system default.
    pub stream_recv_buffer: u32,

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
    /// Header in which the reverse proxy (NPM) reports who connected to it.
    /// Trusted because the container has no published port. Empty: use the TCP peer.
    pub proxy_ip_header: String,
    /// Header carrying the real client IP, set by Cloudflare. Empty: never used.
    pub client_ip_header: String,
    /// `client_ip_header` is honoured only when the proxy saw one of these
    /// addresses (Cloudflare's ranges by default), so it can't be forged by
    /// connecting to the server directly.
    pub client_ip_from: Vec<ipnet::IpNet>,

    pub batch_max: usize,
    /// A title a monitored station sent more than `repeat_max` times within
    /// `repeat_window` is not a song (a show name, an ad, a jingle); 0 = off.
    pub repeat_max: u32,
    pub repeat_window: Duration,
    pub history_days: u32,
    pub checks_days: u32,

    /// GitHub login for the admin pages (`/admin`), from the `AUTH_*`
    /// settings the github-login skill writes. `None` when none is set: the
    /// admin pages don't exist then.
    pub admin: Option<AdminAuth>,
    pub admin_session: Duration,
}

/// `AUTH_URL`, `AUTH_GITHUB_ID`, `AUTH_GITHUB_SECRET`, `AUTH_SECRET` and
/// `AUTH_ALLOWED_EMAILS`. Not `RADIO_` settings: the github-login skill
/// writes and checks them under these names.
#[derive(Clone)]
pub struct AdminAuth {
    /// The service's address, without a path or trailing slash.
    pub url: String,
    pub client_id: String,
    pub client_secret: Secret,
    /// Signs the cookies.
    pub secret: Secret,
    /// Lowercase; only verified GitHub emails on this list get in.
    pub allowed: Vec<String>,
}

// The emails stay out of the startup log too.
impl std::fmt::Debug for AdminAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdminAuth").field("url", &self.url).field("client_id", &self.client_id).field("allowed", &self.allowed.len()).finish_non_exhaustive()
    }
}

impl AdminAuth {
    /// From the environment. None set: `Ok(None)`. Some set, or invalid: an
    /// error, so the service doesn't start with a half-configured login.
    pub fn from_env() -> Result<Option<Self>, String> {
        let get = |n: &str| env::var(n).unwrap_or_default().trim().to_string();
        let (url, id, secret, key, allowed) = (get("AUTH_URL"), get("AUTH_GITHUB_ID"), get("AUTH_GITHUB_SECRET"), get("AUTH_SECRET"), get("AUTH_ALLOWED_EMAILS"));
        if [&url, &id, &secret, &key, &allowed].iter().all(|v| v.is_empty()) {
            return Ok(None);
        }
        Self::new(&url, &id, &secret, &key, &allowed).map(Some)
    }

    pub fn new(url: &str, client_id: &str, client_secret: &str, secret: &str, allowed: &str) -> Result<Self, String> {
        let u = url::Url::parse(url).map_err(|_| "AUTH_URL is not a URL".to_string())?;
        let local = matches!(u.host_str(), Some("localhost" | "127.0.0.1" | "[::1]"));
        if !(u.scheme() == "https" || u.scheme() == "http" && local) {
            return Err("AUTH_URL must be https, except on localhost".into());
        }
        if client_id.is_empty() || client_secret.is_empty() {
            return Err("set AUTH_GITHUB_ID and AUTH_GITHUB_SECRET".into());
        }
        if secret.len() < 32 {
            return Err("set AUTH_SECRET to at least 32 random characters".into());
        }
        let allowed: Vec<String> = allowed.split(',').map(|e| e.trim().to_lowercase()).filter(|e| !e.is_empty()).collect();
        // An empty list is a mistake, not "everyone"; and "*" makes no sense for admin pages.
        if allowed.is_empty() || allowed.iter().any(|e| !e.contains('@') || e.contains('*')) {
            return Err("set AUTH_ALLOWED_EMAILS to comma-separated email addresses (not *)".into());
        }
        Ok(AdminAuth {
            url: url.trim_end_matches('/').to_string(),
            client_id: client_id.to_string(),
            client_secret: Secret(client_secret.to_string()),
            secret: Secret(secret.to_string()),
            allowed,
        })
    }

    pub fn https(&self) -> bool {
        self.url.starts_with("https://")
    }

    pub fn is_allowed(&self, email: &str) -> bool {
        self.allowed.iter().any(|a| a.eq_ignore_ascii_case(email))
    }
}

/// A value kept out of logs: `Config` is logged at startup.
#[derive(Clone, Default)]
pub struct Secret(pub String);

impl std::fmt::Debug for Secret {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_empty() { "\"\"" } else { "\"<redacted>\"" })
    }
}

impl FromStr for Secret {
    type Err = std::convert::Infallible;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Ok(Secret(s.to_string()))
    }
}

/// https://www.cloudflare.com/ips/ (checked 2026-12-24).
pub const CLOUDFLARE_RANGES: &str = "173.245.48.0/20,103.21.244.0/22,103.22.200.0/22,103.31.4.0/22,141.101.64.0/18,108.162.192.0/18,190.93.240.0/20,188.114.96.0/20,197.234.240.0/22,198.41.128.0/17,162.158.0.0/15,104.16.0.0/13,104.24.0.0/14,172.64.0.0/13,131.0.72.0/22,2400:cb00::/32,2606:4700::/32,2803:f800::/32,2405:b500::/32,2405:8100::/32,2a06:98c0::/29,2c0f:f248::/32";

fn var<T: FromStr>(name: &str, default: T) -> T {
    match env::var(format!("RADIO_{name}")) {
        Ok(v) if !v.trim().is_empty() => v.trim().parse().unwrap_or_else(|_| {
            eprintln!("RADIO_{name}={v:?} is not valid, using the default");
            default
        }),
        _ => default,
    }
}

/// A header name. Unlike other settings, an empty value is kept: it turns
/// the header off (`RADIO_PROXY_IP_HEADER=` means "use the TCP peer").
fn header_var(name: &str, default: &str) -> String {
    header_setting(env::var(format!("RADIO_{name}")).ok(), default)
}

fn header_setting(value: Option<String>, default: &str) -> String {
    value.unwrap_or_else(|| default.to_string()).trim().to_ascii_lowercase()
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
            top_n: var("TOP_N", 1000),
            check_budget_per_h: var("CHECK_BUDGET_PER_H", 6500),
            top_refresh: secs("TOP_REFRESH_S", 86_400),
            tier1_interval: secs("TIER1_INTERVAL_S", 180),
            tier2_interval: secs("TIER2_INTERVAL_S", 600),
            tier2_after: secs("TIER2_AFTER_S", 600),
            tier3_interval: secs("TIER3_INTERVAL_S", 3600),
            tier3_after: secs("TIER3_AFTER_S", 86_400),
            tier3_fails: var("TIER3_FAILS", 3),
            platforms: var("PLATFORMS", true),
            listeners_interval: secs("LISTENERS_INTERVAL_S", 3600),
            check_concurrency: var("CHECK_CONCURRENCY", 32),
            check_timeout: secs("CHECK_TIMEOUT_S", 10),
            max_read_bytes: var("MAX_READ_BYTES", 131_072),
            allow_private_networks: var("ALLOW_PRIVATE_NETWORKS", false),
            stream_recv_buffer: var("STREAM_RECV_BUFFER", 4096),
            ondemand_cache: secs("ONDEMAND_CACHE_S", 180),
            ondemand_global_per_min: var("ONDEMAND_GLOBAL_PER_MIN", 30),
            ondemand_per_ip_per_min: var("ONDEMAND_PER_IP_PER_MIN", 5),
            station_info_ttl: secs("STATION_INFO_TTL_S", 86_400),
            rate_per_ip_per_min: var("RATE_PER_IP_PER_MIN", 60),
            ban_after_rejects: var("BAN_AFTER_REJECTS", 10),
            ban_window: secs("BAN_WINDOW_S", 300),
            ban_duration: secs("BAN_DURATION_S", 900),
            proxy_ip_header: header_var("PROXY_IP_HEADER", "x-real-ip"),
            client_ip_header: header_var("CLIENT_IP_HEADER", "cf-connecting-ip"),
            client_ip_from: var("CLIENT_IP_FROM", CLOUDFLARE_RANGES.to_string())
                .split(',')
                .filter_map(|s| {
                    let s = s.trim();
                    (!s.is_empty()).then(|| s.parse().map_err(|_| eprintln!("RADIO_CLIENT_IP_FROM: {s:?} is not a CIDR range")).ok()).flatten()
                })
                .collect(),
            batch_max: var("BATCH_MAX", 100),
            repeat_max: var("REPEAT_MAX", 3),
            repeat_window: secs("REPEAT_WINDOW_S", 3600),
            history_days: var("HISTORY_DAYS", 7),
            checks_days: var("CHECKS_DAYS", 7),
            admin: AdminAuth::from_env().unwrap_or_else(|e| panic!("admin login settings: {e}")),
            admin_session: Duration::from_secs(var("ADMIN_SESSION_HOURS", 168u64) * 3600),
        }
    }

    pub fn admin_enabled(&self) -> bool {
        self.admin.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn empty_header_setting_turns_the_header_off() {
        assert_eq!(header_setting(None, "x-real-ip"), "x-real-ip");
        assert_eq!(header_setting(Some("".into()), "x-real-ip"), "");
        assert_eq!(header_setting(Some("  ".into()), "x-real-ip"), "");
        assert_eq!(header_setting(Some(" X-Forwarded-For ".into()), "x-real-ip"), "x-forwarded-for");
    }

    #[test]
    fn secrets_stay_out_of_debug_output() {
        let s = format!("{:?}", Secret("hunter2".into()));
        assert!(!s.contains("hunter2"));
        let a = AdminAuth::new("https://x.example", "id", "hunter2", &"k".repeat(32), "me@example.com").unwrap();
        let s = format!("{a:?}");
        assert!(!s.contains("hunter2") && !s.contains("me@example.com"), "{s}");
    }

    #[test]
    fn admin_login_settings_are_checked() {
        let key = "k".repeat(32);
        let ok = |url: &str, allowed: &str| AdminAuth::new(url, "id", "secret", &key, allowed);
        assert!(ok("https://radio.example", "Me@Example.com").unwrap().is_allowed("me@example.com"));
        assert!(ok("http://localhost:8080", "me@example.com").is_ok());
        assert!(ok("http://radio.example", "me@example.com").is_err(), "http only on localhost");
        assert!(ok("https://radio.example", "").is_err(), "empty list");
        assert!(ok("https://radio.example", "*").is_err(), "everyone");
        assert!(AdminAuth::new("https://radio.example", "id", "secret", "short", "me@example.com").is_err());
        assert!(AdminAuth::new("https://radio.example", "", "secret", &key, "me@example.com").is_err());
    }
}
