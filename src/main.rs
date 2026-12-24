mod api;
mod config;
mod db;
mod icy;
mod metrics;
mod net;
mod ratelimit;
mod rb;
mod scheduler;
mod search;
mod stream;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::AtomicU64;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::RwLock;
use tracing_subscriber::EnvFilter;

use config::Config;
use db::Db;
use ratelimit::Limiter;
use rb::Rb;
use scheduler::Watched;

#[derive(Default)]
pub struct Stats {
    pub scheduled_checks: AtomicU64,
    pub live_checks: AtomicU64,
    pub live_denied: AtomicU64,
    pub rate_limited: AtomicU64,
    /// Bytes received from radio streams (scheduled and live checks).
    pub stream_bytes: metrics::Meter,
    /// Bytes of API response bodies sent to clients (before Cloudflare).
    pub response_bytes: metrics::Meter,
    pub cpu: metrics::CpuSampler,
    pub net: metrics::NetSampler,
}

pub struct AppState {
    pub cfg: Config,
    pub db: Db,
    pub rb: Rb,
    pub streams: stream::StreamClient,
    pub limiter: Limiter,
    pub watched: RwLock<HashMap<String, Watched>>,
    pub stats: Stats,
    pub started: Instant,
    inflight: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    unknown: Mutex<HashMap<String, Instant>>,
}

impl AppState {
    pub fn inflight_lock(&self, uuid: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut m = self.inflight.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, l| Arc::strong_count(l) > 1);
        m.entry(uuid.to_string()).or_default().clone()
    }

    /// Uuids Radio Browser did not know, remembered for an hour.
    pub fn remember_unknown(&self, uuid: &str) {
        let mut m = self.unknown.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() > 10_000 {
            let now = Instant::now();
            m.retain(|_, t| now.duration_since(*t) < Duration::from_secs(3600));
            if m.len() > 10_000 {
                m.clear();
            }
        }
        m.insert(uuid.to_string(), Instant::now());
    }

    pub fn unknown_recent(&self, uuid: &str) -> bool {
        let m = self.unknown.lock().unwrap_or_else(|e| e.into_inner());
        m.get(uuid).is_some_and(|t| t.elapsed() < Duration::from_secs(3600))
    }
}

pub fn now_ts() -> i64 {
    chrono::Utc::now().timestamp()
}

pub fn iso(ts: i64) -> String {
    chrono::DateTime::from_timestamp(ts, 0).map(|d| d.format("%Y-%m-%dT%H:%M:%SZ").to_string()).unwrap_or_default()
}

/// Checks one station and stores the result. Returns true when its title changed.
pub async fn check_station(st: &AppState, uuid: &str, name: &str, url: &str, record_play: bool) -> bool {
    let cfg = &st.cfg;
    let probe = icy::probe(&st.streams, url, cfg.check_timeout, cfg.max_read_bytes, cfg.allow_private_networks).await;
    let cleaned = probe.title.as_deref().map(|raw| {
        let icy_name = probe.info.as_ref().and_then(|i| i.icy_name.clone()).unwrap_or_default();
        icy::clean(raw, &[name, &icy_name])
    });
    tracing::debug!(uuid, ok = probe.ok, title = ?probe.title, err = ?probe.error, bytes = probe.bytes, "checked");
    st.stats.stream_bytes.add(probe.bytes, now_ts());
    match st.db.save_check(uuid.to_string(), probe, cleaned, record_play, now_ts()).await {
        Ok(changed) => changed,
        Err(e) => {
            tracing::error!("saving check for {uuid}: {e}");
            false
        }
    }
}

async fn shutdown() {
    let ctrl_c = async { tokio::signal::ctrl_c().await.ok(); };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! { _ = ctrl_c => {}, _ = term => {} }
    tracing::info!("shutting down");
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info")))
        .init();
    #[allow(deprecated)] // ring: fine for our use, avoids aws-lc build deps
    let _ = rustls::crypto::ring::default_provider().install_default();

    let cfg = Config::from_env();
    tracing::info!(?cfg, "starting viboplr-radio-api {}", env!("CARGO_PKG_VERSION"));
    let db = Db::open(&cfg.db_path).expect("opening the database");

    let st = Arc::new(AppState {
        rb: Rb::new(net::api_client(&cfg), cfg.rb_servers.clone()),
        streams: stream::StreamClient::new(&cfg),
        limiter: Limiter::new(cfg.rate_per_ip_per_min, cfg.ondemand_per_ip_per_min, cfg.ondemand_global_per_min, cfg.ban_after_rejects, cfg.ban_window, cfg.ban_duration),
        watched: RwLock::new(HashMap::new()),
        stats: Stats::default(),
        started: Instant::now(),
        inflight: Mutex::new(HashMap::new()),
        unknown: Mutex::new(HashMap::new()),
        db,
        cfg,
    });

    // Top list: now, then every TOP_REFRESH_S.
    {
        let st = st.clone();
        tokio::spawn(async move {
            scheduler::refresh_top(&st, false).await;
            let mut every = tokio::time::interval(st.cfg.top_refresh);
            every.tick().await;
            loop {
                every.tick().await;
                scheduler::refresh_top(&st, true).await;
            }
        });
    }
    tokio::spawn(scheduler::run(st.clone()));
    // Retention, hourly.
    {
        let st = st.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(3600));
            loop {
                every.tick().await;
                match st.db.prune(st.cfg.history_days, st.cfg.checks_days, now_ts()).await {
                    Ok((p, c)) if p + c > 0 => tracing::info!("pruned {p} plays and {c} checks"),
                    Ok(_) => {}
                    Err(e) => tracing::error!("prune: {e}"),
                }
            }
        });
    }
    {
        let st = st.clone();
        tokio::spawn(async move {
            let mut every = tokio::time::interval(Duration::from_secs(60));
            loop {
                every.tick().await;
                st.limiter.cleanup();
                st.stats.cpu.sample();
                st.stats.net.sample(now_ts());
            }
        });
    }

    let listener = tokio::net::TcpListener::bind(&st.cfg.bind).await.expect("binding");
    tracing::info!("listening on {}", st.cfg.bind);
    axum::serve(listener, api::router(st.clone()).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown())
        .await
        .expect("server");
}
