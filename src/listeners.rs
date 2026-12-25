//! Listener counts from stream servers' status pages: Icecast
//! `/status-json.xsl` and Shoutcast v2 `/stats?json=1`. One request per
//! server lists every mount on it. Measured on Radio Browser's top 1,000 on
//! 2026-12-25 (`tools/platforms.mjs`): 107 stations through Icecast (median
//! page 10 KB, some over 200 KB) and 77 through Shoutcast v2 (~560 B).
//!
//! Every `listeners_interval`, the monitored stations are grouped by server.
//! A server that answered is asked again next time; one that didn't is asked
//! again after `RETRY_UNSUPPORTED_S`. Status pages are fetched through
//! `stream.rs`, so the same address checks apply as for streams.

use std::collections::HashMap;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::Duration;

use futures_util::stream::{self, StreamExt};
use serde_json::Value;
use url::Url;

use crate::{now_ts, AppState};

/// Largest status page we read.
const MAX_PAGE: usize = 512 * 1024;
/// Ask a server without a status page again after a day.
const RETRY_UNSUPPORTED_S: i64 = 86_400;
const CONCURRENCY: usize = 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Icecast,
    Shoutcast,
}

impl Kind {
    pub fn name(self) -> &'static str {
        match self {
            Kind::Icecast => "icecast",
            Kind::Shoutcast => "shoutcast",
        }
    }

    fn path(self) -> &'static str {
        match self {
            Kind::Icecast => "/status-json.xsl",
            Kind::Shoutcast => "/stats?json=1",
        }
    }
}

/// What we know of a server: which status page it has, if any, and when we
/// last looked.
#[derive(Debug, Clone, Copy)]
pub struct Server {
    pub kind: Option<Kind>,
    pub checked_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Mount {
    pub path: String,
    pub listeners: Option<i64>,
    pub peak: Option<i64>,
}

/// A station's listeners, as stored.
#[derive(Debug, Clone)]
pub struct Count {
    pub uuid: String,
    pub current: Option<i64>,
    pub peak: Option<i64>,
    pub source: &'static str,
}

fn int(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| v.as_str().and_then(|s| s.trim().parse().ok()))
}

fn path_of(s: &str) -> String {
    match Url::parse(s) {
        Ok(u) => u.path().to_string(),
        Err(_) if s.starts_with('/') => s.split('?').next().unwrap_or(s).to_string(),
        Err(_) => format!("/{s}"),
    }
}

pub fn parse_icecast(body: &str) -> Option<Vec<Mount>> {
    // Some Icecast versions write an empty title as `"title": -`.
    let fixed = body.replace("\"title\": -,", "\"title\": null,").replace("\"title\":-,", "\"title\":null,");
    let v: Value = serde_json::from_str(&fixed).ok()?;
    let stats = v.get("icestats")?;
    let sources = match stats.get("source") {
        None | Some(Value::Null) => vec![],
        Some(Value::Array(a)) => a.clone(),
        Some(o) => vec![o.clone()],
    };
    Some(
        sources
            .iter()
            .filter_map(|s| {
                let url = s.get("listenurl")?.as_str()?;
                Some(Mount { path: path_of(url), listeners: s.get("listeners").and_then(int), peak: s.get("listener_peak").and_then(int) })
            })
            .collect(),
    )
}

pub fn parse_shoutcast(body: &str) -> Option<Vec<Mount>> {
    let v: Value = serde_json::from_str(body).ok()?;
    let streams = match v.get("streams") {
        Some(Value::Array(a)) => a.clone(),
        _ if v.get("currentlisteners").is_some() => vec![v.clone()],
        _ => return None,
    };
    Some(
        streams
            .iter()
            .map(|s| Mount {
                path: s.get("streampath").and_then(Value::as_str).map(path_of).unwrap_or_default(),
                listeners: s.get("currentlisteners").and_then(int),
                peak: s.get("peaklisteners").and_then(int),
            })
            .collect(),
    )
}

/// The mount a stream URL path plays. A Shoutcast server with one stream
/// serves it at any path.
pub fn find<'a>(mounts: &'a [Mount], path: &str, kind: Kind) -> Option<&'a Mount> {
    mounts.iter().find(|m| !m.path.is_empty() && m.path == path).or(match (kind, mounts) {
        (Kind::Shoutcast, [only]) => Some(only),
        _ => None,
    })
}

async fn fetch(st: &AppState, origin: &Url, kind: Kind, received: &AtomicU64) -> Option<Vec<Mount>> {
    let url = origin.join(kind.path()).ok()?;
    let mut resp = tokio::time::timeout(st.cfg.check_timeout, st.streams.get(url, received)).await.ok()?.ok()?;
    let ctype = resp.headers.get("content-type").and_then(|v| v.to_str().ok()).unwrap_or_default().to_ascii_lowercase();
    // A server that ignores the path may answer with audio.
    if resp.status != 200 || ctype.starts_with("audio/") || ctype.contains("mpegurl") || ctype.contains("ogg") {
        return None;
    }
    let mut body = Vec::new();
    let read = async {
        while body.len() < MAX_PAGE {
            match resp.chunk(received).await {
                Ok(Some(c)) => body.extend_from_slice(&c),
                Ok(None) => return true,
                Err(_) => return false,
            }
        }
        false
    };
    if !tokio::time::timeout(st.cfg.check_timeout, read).await.unwrap_or(false) {
        return None;
    }
    let text = String::from_utf8_lossy(&body);
    match kind {
        Kind::Icecast => parse_icecast(&text),
        Kind::Shoutcast => parse_shoutcast(&text),
    }
}

/// Asks every server of the monitored stations that is due, and stores what
/// they report.
pub async fn refresh(st: &Arc<AppState>) {
    let now = now_ts();
    let mut by_origin: HashMap<String, (Url, Vec<(String, String)>)> = HashMap::new();
    for (uuid, w) in st.watched.read().await.iter() {
        let Ok(u) = Url::parse(&w.url) else { continue };
        let Ok(origin) = u.join("/") else { continue };
        by_origin.entry(origin.to_string()).or_insert_with(|| (origin, Vec::new())).1.push((uuid.clone(), u.path().to_string()));
    }
    let known = st.servers.lock().unwrap_or_else(|e| e.into_inner()).clone();
    let due: Vec<_> = by_origin
        .into_iter()
        .filter(|(o, _)| known.get(o).is_none_or(|s| s.kind.is_some() || now - s.checked_at >= RETRY_UNSUPPORTED_S))
        .collect();
    let received = AtomicU64::new(0);
    let results: Vec<(String, Server, Vec<Count>)> = stream::iter(due)
        .map(|(key, (origin, stations))| {
            let kinds: Vec<Kind> = match known.get(&key).and_then(|s| s.kind) {
                Some(k) => vec![k],
                None => vec![Kind::Icecast, Kind::Shoutcast],
            };
            let received = &received;
            async move {
                for kind in kinds {
                    if let Some(mounts) = fetch(st, &origin, kind, received).await {
                        let counts = stations
                            .iter()
                            .filter_map(|(uuid, path)| {
                                let m = find(&mounts, path, kind)?;
                                Some(Count { uuid: uuid.clone(), current: m.listeners, peak: m.peak, source: kind.name() })
                            })
                            .collect();
                        return (key, Server { kind: Some(kind), checked_at: now }, counts);
                    }
                }
                (key, Server { kind: None, checked_at: now }, Vec::new())
            }
        })
        .buffer_unordered(CONCURRENCY)
        .collect()
        .await;
    st.stats.status_bytes.add(received.into_inner(), now_ts());

    let mut counts = Vec::new();
    let mut servers = 0;
    {
        let mut known = st.servers.lock().unwrap_or_else(|e| e.into_inner());
        for (key, server, c) in results {
            servers += server.kind.is_some() as usize;
            known.insert(key, server);
            counts.extend(c);
        }
        // Forget servers no monitored station uses any more.
        if known.len() > 20_000 {
            known.retain(|_, s| now - s.checked_at < RETRY_UNSUPPORTED_S);
        }
    }
    let n = counts.len();
    if let Err(e) = st.db.save_listeners(counts, now_ts()).await {
        tracing::error!("saving listeners: {e}");
    }
    tracing::info!("listeners: {n} stations from {servers} servers");
}

pub async fn run(st: Arc<AppState>) {
    let every = st.cfg.listeners_interval;
    if every.is_zero() {
        return;
    }
    // Let the monitored set fill first.
    tokio::time::sleep(Duration::from_secs(300)).await;
    let mut tick = tokio::time::interval(every);
    loop {
        tick.tick().await;
        refresh(&st).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_icecast_status() {
        let one = r#"{"icestats":{"admin":"x","source":{"listenurl":"http://s.example:8000/live.mp3","listeners":12,"listener_peak":40,"title": -,"genre":"pop"}}}"#;
        assert_eq!(parse_icecast(one).unwrap(), [Mount { path: "/live.mp3".into(), listeners: Some(12), peak: Some(40) }]);
        let many = r#"{"icestats":{"source":[{"listenurl":"http://s/a","listeners":"3"},{"listenurl":"http://s/b","listeners":5,"listener_peak":9}]}}"#;
        let m = parse_icecast(many).unwrap();
        assert_eq!(find(&m, "/b", Kind::Icecast).unwrap().listeners, Some(5));
        assert_eq!(find(&m, "/a", Kind::Icecast).unwrap().listeners, Some(3));
        assert_eq!(find(&m, "/c", Kind::Icecast), None);
        // A server with no source running, and pages that aren't status pages.
        assert_eq!(parse_icecast(r#"{"icestats":{"admin":"x"}}"#).unwrap(), []);
        assert_eq!(parse_icecast("<html>404</html>"), None);
        assert_eq!(parse_icecast(r#"{"other":1}"#), None);
    }

    #[test]
    fn parses_shoutcast_stats() {
        let v2 = r#"{"totalstreams":2,"streams":[{"id":1,"currentlisteners":7,"peaklisteners":20,"streampath":"/stream"},{"id":2,"currentlisteners":1,"peaklisteners":2,"streampath":"/aac"}]}"#;
        let m = parse_shoutcast(v2).unwrap();
        assert_eq!(find(&m, "/aac", Kind::Shoutcast).unwrap().listeners, Some(1));
        assert_eq!(find(&m, "/;", Kind::Shoutcast), None, "several streams: the path must match");
        let single = r#"{"currentlisteners":4,"peaklisteners":11,"songtitle":"A - B"}"#;
        let m = parse_shoutcast(single).unwrap();
        assert_eq!(find(&m, "/;", Kind::Shoutcast).unwrap().peak, Some(11), "one stream serves any path");
        assert_eq!(parse_shoutcast(r#"{"icestats":{}}"#), None);
    }
}
