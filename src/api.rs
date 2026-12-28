//! HTTP API.

use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::Ordering;
use std::sync::Arc;

use axum::extract::{ConnectInfo, MatchedPath, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::get;
use axum::{Extension, Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::db::{Found, Now, Station};
use crate::ratelimit::{Kind, Verdict};
use crate::{iso, now_ts, AppState};

#[derive(Clone, Copy)]
struct ClientIp(IpAddr);

pub fn router(st: Arc<AppState>) -> Router {
    let api = Router::new()
        .route("/json/stations/{uuid}", get(station))
        .route("/json/stations/{uuid}/now", get(station_now))
        .route("/json/stations/{uuid}/history", get(history))
        .route("/json/stations/{uuid}/status", get(status))
        .route("/json/now", get(now_batch))
        .route("/json/onair", get(on_air))
        .route("/json/search/now", get(search_now))
        .route("/json/search/plays", get(search_plays))
        .route("/json/search/stations", get(search_stations))
        .route("/json/classify", get(classify))
        .route("/json/stats", get(stats))
        .layer(middleware::from_fn_with_state(st.clone(), rate_limit));
    let mut app = Router::new()
        .route("/", get(index))
        .route("/health", get(|| async { "ok" }))
        .merge(api);
    if st.cfg.admin_enabled() {
        app = app.merge(crate::admin::router(st.clone()));
    }
    app.fallback(|| async { err(StatusCode::NOT_FOUND, "not found", None) })
        .layer(middleware::from_fn_with_state(st.clone(), common_headers))
        .with_state(st)
}

// ---------- errors and helpers ----------

pub(crate) fn err(code: StatusCode, msg: &str, retry_after: Option<u64>) -> Response {
    let mut r = (code, Json(json!({ "error": msg, "retry_after": retry_after }))).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    if let Some(s) = retry_after {
        r.headers_mut().insert(header::RETRY_AFTER, HeaderValue::from(s));
    }
    r
}

fn ok(v: Value, max_age: u32) -> Response {
    let mut r = Json(v).into_response();
    r.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_str(&format!("public, max-age={max_age}")).unwrap());
    r
}

pub(crate) fn internal(e: impl std::fmt::Display) -> Response {
    tracing::error!("{e}");
    err(StatusCode::INTERNAL_SERVER_ERROR, "internal error", None)
}

pub(crate) fn valid_uuid(s: &str) -> bool {
    s.len() == 36
        && s.chars().enumerate().all(|(i, c)| if matches!(i, 8 | 13 | 18 | 23) { c == '-' } else { c.is_ascii_hexdigit() })
}

fn now_json(n: &Option<Now>) -> Value {
    match n {
        None => Value::Null,
        Some(n) => json!({
            "raw": n.raw, "artist": n.artist, "title": n.title, "is_song": n.is_song,
            "album": n.album, "art_url": n.art_url,
            "since": iso(n.since), "checked_at": iso(n.checked_at),
        }),
    }
}

fn station_json(s: &Station) -> Value {
    json!({
        "stationuuid": s.uuid, "name": s.name, "homepage": s.homepage, "favicon": s.favicon,
        "countrycode": s.countrycode, "codec": s.codec, "bitrate": s.bitrate, "tags": s.tags,
        "top_rank": s.top_rank,
    })
}

async fn common_headers(State(st): State<Arc<AppState>>, req: Request, next: Next) -> Response {
    // The admin pages set their own headers and are not public traffic.
    let admin = req.uri().path() == "/admin" || req.uri().path().starts_with("/admin/");
    let mut r = next.run(req).await;
    if admin {
        return r;
    }
    // Our responses are built whole, so their size is known.
    if let Some(n) = axum::body::HttpBody::size_hint(r.body()).exact() {
        st.stats.response_bytes.add(n, now_ts());
    }
    let h = r.headers_mut();
    h.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, HeaderValue::from_static("*"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    r
}

fn header_ip(headers: &HeaderMap, name: &str) -> Option<IpAddr> {
    if name.is_empty() {
        return None;
    }
    headers.get(name)?.to_str().ok()?.split(',').next()?.trim().parse().ok()
}

/// The address to rate-limit: Cloudflare's `CF-Connecting-IP` when the request
/// really came through Cloudflare, otherwise whoever connected to the proxy.
pub fn client_ip(cfg: &crate::config::Config, headers: &HeaderMap, peer: SocketAddr) -> IpAddr {
    let edge = header_ip(headers, &cfg.proxy_ip_header).unwrap_or(peer.ip());
    let edge = match edge {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(edge),
        v4 => v4,
    };
    if cfg.client_ip_from.iter().any(|n| n.contains(&edge))
        && let Some(ip) = header_ip(headers, &cfg.client_ip_header)
    {
        return ip;
    }
    edge
}

async fn rate_limit(State(st): State<Arc<AppState>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, mut req: Request, next: Next) -> Response {
    let ip = client_ip(&st.cfg, req.headers(), peer);
    let t = now_ts();
    st.ops.requests.add(1, t);
    if let Some(p) = req.extensions().get::<MatchedPath>() {
        st.ops.route(p.as_str());
    }
    match st.limiter.check(ip, Kind::Request) {
        Verdict::Allow => {
            req.extensions_mut().insert(ClientIp(ip));
            next.run(req).await
        }
        Verdict::Limited(s) => {
            st.stats.rate_limited.fetch_add(1, Ordering::Relaxed);
            st.ops.limited.add(1, t);
            err(StatusCode::TOO_MANY_REQUESTS, "too many requests", Some(s))
        }
        Verdict::Banned(s) => {
            st.stats.rate_limited.fetch_add(1, Ordering::Relaxed);
            st.ops.limited.add(1, t);
            err(StatusCode::TOO_MANY_REQUESTS, "too many requests; temporarily blocked", Some(s))
        }
    }
}

/// Counts how an on-demand lookup ended, for the admin pages.
fn count_outcome(st: &AppState, r: &Result<Resolved, Response>) {
    // A real station we don't monitor: a candidate for pinning.
    if let Ok(r) = r
        && !r.monitored
    {
        st.ops.want(&r.station.uuid, now_ts());
    }
    st.ops.outcome(match r {
        Ok(r) => r.source,
        Err(e) => match e.status() {
            StatusCode::BAD_REQUEST => "invalid uuid",
            StatusCode::NOT_FOUND => "unknown station",
            StatusCode::SERVICE_UNAVAILABLE => "no budget (503)",
            StatusCode::BAD_GATEWAY => "radio browser down",
            _ => "error",
        },
    });
}

// ---------- resolving a station (monitored, cached or live) ----------

struct Resolved {
    station: Station,
    monitored: bool,
    tier: Option<u8>,
    /// Where a monitored station's titles come from: icy | zeno | triton.
    title_source: Option<&'static str>,
    now: Option<Now>,
    /// monitor | cache | live | stale | unavailable
    source: &'static str,
    /// The uuid whose checks answer for this station: another candidate with
    /// the same stream (`dupes.rs`), or the station itself.
    data: String,
}

/// The uuid to read a station's monitoring data from: the candidate checked
/// for its stream when it is a duplicate of a monitored one, else itself.
fn answering(st: &AppState, watched: &std::collections::HashMap<String, crate::scheduler::Watched>, uuid: &str) -> String {
    let data = st.stream_of(uuid);
    if data != uuid && watched.contains_key(&data) { data } else { uuid.to_string() }
}

async fn resolve(st: &Arc<AppState>, uuid: &str, ip: IpAddr) -> Result<Resolved, Response> {
    if !valid_uuid(uuid) {
        return Err(err(StatusCode::BAD_REQUEST, "invalid station uuid", None));
    }
    let uuid = uuid.to_ascii_lowercase();
    let t = now_ts();

    let (data, tier, title_source) = {
        let w = st.watched.read().await;
        let data = answering(st, &w, &uuid);
        match w.get(&data) {
            Some(x) => (data, Some(x.tier(&st.cfg, t)), Some(x.source.name())),
            None => (data, None, None),
        }
    };
    if tier.is_some() {
        // The station's own details; what it plays from the stream checked.
        let station = st.db.station(uuid.clone()).await.map_err(internal)?;
        let now = st.db.now(data.clone()).await.map_err(internal)?;
        if let Some(station) = station {
            return Ok(Resolved { station, monitored: true, tier, title_source, now, source: "monitor", data });
        }
    }

    if st.unknown_recent(&uuid) {
        return Err(err(StatusCode::NOT_FOUND, "station not found in Radio Browser", None));
    }

    let cache = st.cfg.ondemand_cache.as_secs() as i64;
    let mut station = st.db.station(uuid.clone()).await.map_err(internal)?;
    let mut now = st.db.now(uuid.clone()).await.map_err(internal)?;
    let fresh = |n: &Option<Now>| n.as_ref().is_some_and(|n| t - n.checked_at < cache);
    if let (Some(s), true) = (&station, fresh(&now)) {
        return Ok(Resolved { station: s.clone(), monitored: false, tier: None, title_source: None, now, source: "cache", data: uuid.clone() });
    }

    // One live check per station at a time; others wait and get its result.
    let lock = st.inflight_lock(&uuid);
    let _guard = lock.lock().await;
    station = st.db.station(uuid.clone()).await.map_err(internal)?;
    now = st.db.now(uuid.clone()).await.map_err(internal)?;
    if let (Some(s), true) = (&station, fresh(&now)) {
        return Ok(Resolved { station: s.clone(), monitored: false, tier: None, title_source: None, now, source: "cache", data: uuid.clone() });
    }

    // Budget: per IP first, then service-wide.
    let denied = match st.limiter.check(ip, Kind::Live) {
        Verdict::Allow if st.limiter.take_global_live() => None,
        Verdict::Allow => Some(30),
        Verdict::Limited(s) | Verdict::Banned(s) => Some(s),
    };
    if let Some(retry) = denied {
        st.stats.live_denied.fetch_add(1, Ordering::Relaxed);
        return match station {
            Some(s) => Ok(Resolved { station: s, monitored: false, tier: None, title_source: None, source: if now.is_some() { "stale" } else { "unavailable" }, now, data: uuid.clone() }),
            None => Err(err(StatusCode::SERVICE_UNAVAILABLE, "this station is not monitored and the live check budget is used up; try again later", Some(retry))),
        };
    }

    let ttl = st.cfg.station_info_ttl.as_secs() as i64;
    if station.as_ref().is_none_or(|s| t - s.fetched_at >= ttl) {
        match st.rb.by_uuid(&uuid).await {
            Ok(Some(rb)) => {
                st.db.save_station(rb, t).await.map_err(internal)?;
                station = st.db.station(uuid.clone()).await.map_err(internal)?;
            }
            Ok(None) => {
                st.remember_unknown(&uuid);
                return Err(err(StatusCode::NOT_FOUND, "station not found in Radio Browser", None));
            }
            Err(e) if station.is_none() => {
                tracing::warn!("Radio Browser lookup failed: {e}");
                return Err(err(StatusCode::BAD_GATEWAY, "Radio Browser is not reachable", Some(60)));
            }
            Err(_) => {} // keep the old copy
        }
    }
    let Some(station) = station else { return Err(internal("station vanished")) };

    st.stats.live_checks.fetch_add(1, Ordering::Relaxed);
    // A second metadata block only for a station whose last check had a title.
    let second_block = now.as_ref().is_some_and(|n| n.raw.is_some());
    crate::check_station(st, &uuid, &station.name, &station.url, false, true, second_block).await;
    let now = st.db.now(uuid.clone()).await.map_err(internal)?;
    Ok(Resolved { station, monitored: false, tier: None, title_source: None, now, source: "live", data: uuid })
}

// ---------- handlers ----------

async fn station(State(st): State<Arc<AppState>>, Extension(ClientIp(ip)): Extension<ClientIp>, Path(uuid): Path<String>) -> Response {
    let r = resolve(&st, &uuid, ip).await;
    count_outcome(&st, &r);
    let r = match r {
        Ok(r) => r,
        Err(e) => return e,
    };
    let t = now_ts();
    let u = r.data.clone();
    let (stream, checks, uptime, listeners) = match (
        st.db.stream_info(u.clone()).await,
        st.db.last_checks(u.clone(), 1).await,
        st.db.uptime(u.clone(), t).await,
        st.db.listeners(u.clone()).await,
    ) {
        (Ok(a), Ok(b), Ok(c), Ok(d)) => (a, b, c, d),
        (Err(e), _, _, _) | (_, Err(e), _, _) | (_, _, Err(e), _) | (_, _, _, Err(e)) => return internal(e),
    };
    let last = checks.first();
    let mut v = station_json(&r.station);
    let o = v.as_object_mut().unwrap();
    o.insert("monitored".into(), json!(r.monitored));
    o.insert("tier".into(), json!(r.tier));
    o.insert("title_source".into(), json!(r.title_source.unwrap_or("icy")));
    o.insert("now".into(), now_json(&r.now));
    o.insert("now_source".into(), json!(r.source));
    // Listed again in Radio Browser: answered from the stream checked for it.
    o.insert("same_stream_as".into(), json!((r.data != r.station.uuid).then_some(&r.data)));
    o.insert("stream".into(), stream.unwrap_or(Value::Null));
    o.insert("status".into(), json!({
        "online": last.map(|c| c.ok),
        "last_check": last.map(|c| iso(c.at)),
        "http_status": last.and_then(|c| c.http_status),
        "ttfb_ms": last.and_then(|c| c.ttfb_ms),
        "error": last.and_then(|c| c.error.clone()),
        "uptime_24h": uptime.uptime_24h,
        "uptime_7d": uptime.uptime_7d,
    }));
    o.insert("listeners".into(), match listeners {
        Some((current, peak, source, at)) => json!({ "current": current, "peak": peak, "source": source, "updated_at": iso(at) }),
        None => Value::Null,
    });
    o.insert("schedule".into(), Value::Null);
    ok(v, 30)
}

async fn station_now(State(st): State<Arc<AppState>>, Extension(ClientIp(ip)): Extension<ClientIp>, Path(uuid): Path<String>) -> Response {
    let r = resolve(&st, &uuid, ip).await;
    count_outcome(&st, &r);
    match r {
        Ok(r) => ok(json!({
            "stationuuid": r.station.uuid, "name": r.station.name, "monitored": r.monitored,
            "source": r.source, "now": now_json(&r.now),
        }), 30),
        Err(e) => e,
    }
}

#[derive(Deserialize)]
struct HistoryQuery {
    limit: Option<u32>,
    before: Option<String>,
    all: Option<bool>,
}

fn parse_time(s: &str) -> Option<i64> {
    s.parse::<i64>().ok().or_else(|| chrono::DateTime::parse_from_rfc3339(s).ok().map(|d| d.timestamp()))
}

async fn history(State(st): State<Arc<AppState>>, Path(uuid): Path<String>, Query(q): Query<HistoryQuery>) -> Response {
    if !valid_uuid(&uuid) {
        return err(StatusCode::BAD_REQUEST, "invalid station uuid", None);
    }
    let uuid = uuid.to_ascii_lowercase();
    let before = match q.before.as_deref().map(parse_time) {
        Some(None) => return err(StatusCode::BAD_REQUEST, "before: use an ISO 8601 time or unix seconds", None),
        Some(Some(t)) => Some(t),
        None => None,
    };
    let (data, monitored) = {
        let w = st.watched.read().await;
        let data = answering(&st, &w, &uuid);
        let m = w.contains_key(&data);
        (data, m)
    };
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let plays = match st.db.history(data, limit, before, !q.all.unwrap_or(false)).await {
        Ok(p) => p,
        Err(e) => return internal(e),
    };
    let plays: Vec<Value> = plays
        .iter()
        .map(|p| json!({
            "started_at": iso(p.started_at), "raw": p.raw, "artist": p.artist, "title": p.title, "is_song": p.is_song,
            "album": p.album, "art_url": p.art_url,
        }))
        .collect();
    ok(json!({ "stationuuid": uuid, "monitored": monitored, "history_days": st.cfg.history_days, "plays": plays }), 60)
}

async fn status(State(st): State<Arc<AppState>>, Path(uuid): Path<String>) -> Response {
    if !valid_uuid(&uuid) {
        return err(StatusCode::BAD_REQUEST, "invalid station uuid", None);
    }
    let uuid = uuid.to_ascii_lowercase();
    let t = now_ts();
    let (data, tier) = {
        let w = st.watched.read().await;
        let data = answering(&st, &w, &uuid);
        let tier = w.get(&data).map(|x| x.tier(&st.cfg, t));
        (data, tier)
    };
    let (checks, uptime) = match (st.db.last_checks(data.clone(), 20).await, st.db.uptime(data, t).await) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return internal(e),
    };
    let checks: Vec<Value> = checks
        .iter()
        .map(|c| json!({ "at": iso(c.at), "ok": c.ok, "http_status": c.http_status, "ttfb_ms": c.ttfb_ms, "error": c.error }))
        .collect();
    ok(json!({
        "stationuuid": uuid, "monitored": tier.is_some(), "tier": tier,
        "online": checks.first().map(|c| c["ok"].clone()),
        "uptime_24h": uptime.uptime_24h, "uptime_7d": uptime.uptime_7d, "checks_24h": uptime.checks_24h,
        "checks": checks,
    }), 30)
}

#[derive(Deserialize)]
struct BatchQuery {
    uuids: String,
}

/// Cached data only: a batch never starts live checks.
async fn now_batch(State(st): State<Arc<AppState>>, Query(q): Query<BatchQuery>) -> Response {
    let mut uuids: Vec<String> = q.uuids.split(',').map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty()).collect();
    uuids.dedup();
    if uuids.is_empty() || uuids.len() > st.cfg.batch_max {
        return err(StatusCode::BAD_REQUEST, &format!("give 1 to {} comma separated uuids", st.cfg.batch_max), None);
    }
    if let Some(bad) = uuids.iter().find(|u| !valid_uuid(u)) {
        return err(StatusCode::BAD_REQUEST, &format!("invalid station uuid: {bad}"), None);
    }
    // Duplicates of a monitored stream: what it plays, under their own name.
    let data: Vec<String> = {
        let w = st.watched.read().await;
        uuids.iter().map(|u| answering(&st, &w, u)).collect()
    };
    let (rows, streams) = match (st.db.now_many(uuids.clone()).await, st.db.now_many(data.clone()).await) {
        (Ok(a), Ok(b)) => (a, b),
        (Err(e), _) | (_, Err(e)) => return internal(e),
    };
    let w = st.watched.read().await;
    let out: Vec<Value> = rows
        .iter()
        .zip(streams.iter().zip(&data))
        .map(|((u, name, _), ((_, _, n), d))| json!({ "stationuuid": u, "name": name, "monitored": w.contains_key(d), "now": now_json(n) }))
        .collect();
    ok(Value::Array(out), 30)
}

#[derive(Deserialize)]
struct ClassifyQuery {
    title: Option<String>,
    uuid: Option<String>,
    name: Option<String>,
}

/// Is this stream title a song? For a player that reads titles from the
/// stream itself. `classify` with the station's names (what this service
/// knows of the station, plus `name` from the client) and the admin's
/// blocklist, then the repetition rule against the station's history. Never
/// checks the stream; an unknown uuid just has no names or history to add.
async fn classify(State(st): State<Arc<AppState>>, Query(q): Query<ClassifyQuery>) -> Response {
    // Stored titles are cut at 300 characters (`icy::parse_stream_title`).
    let raw: String = q.title.as_deref().unwrap_or("").trim().chars().take(300).collect();
    if raw.is_empty() {
        return err(StatusCode::BAD_REQUEST, "give title", None);
    }
    let client_name: String = q.name.as_deref().unwrap_or("").trim().chars().take(200).collect();
    let uuid = match q.uuid.as_deref().map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) if !valid_uuid(u) => return err(StatusCode::BAD_REQUEST, "invalid station uuid", None),
        Some(u) => Some(u.to_ascii_lowercase()),
        None => None,
    };
    // The station's names, and those of the entry whose checks answer for it
    // (a duplicate of a monitored stream), as the monitor classified with.
    let (mut names, mut history) = (Vec::new(), None);
    if let Some(u) = &uuid {
        let data = answering(&st, &*st.watched.read().await, u);
        for s in [u.clone(), data.clone()] {
            match st.db.station(s).await {
                Ok(Some(s)) => names.push(s.name),
                Ok(None) => {}
                Err(e) => return internal(e),
            }
        }
        match st.db.stream_info(data.clone()).await {
            Ok(info) => names.extend(info.as_ref().and_then(|i| i["icy_name"].as_str()).map(str::to_string)),
            Err(e) => return internal(e),
        }
        history = Some(data);
    }
    names.push(client_name);
    names.dedup();
    let names: Vec<&str> = names.iter().map(String::as_str).collect();
    let (cl, why) = match st.verdict(history.as_deref(), &raw, &names).await {
        Ok(v) => v,
        Err(e) => return internal(e),
    };
    ok(json!({
        "stationuuid": uuid, "raw": raw, "is_song": cl.is_song, "artist": cl.artist, "title": cl.title, "reason": why,
    }), 60)
}

#[derive(Deserialize)]
struct SearchQuery {
    artist: Option<String>,
    title: Option<String>,
    q: Option<String>,
    all: Option<bool>,
    limit: Option<u32>,
    before: Option<String>,
    since: Option<String>,
}

impl SearchQuery {
    fn fts(&self) -> Result<String, Response> {
        crate::search::fts_query(self.artist.as_deref(), self.title.as_deref(), self.q.as_deref())
            .ok_or_else(|| err(StatusCode::BAD_REQUEST, "give artist, title or q, with at least 2 letters or digits", None))
    }

    fn limit(&self) -> u32 {
        self.limit.unwrap_or(50).clamp(1, 100)
    }
}

fn time_param(name: &str, v: Option<&str>) -> Result<Option<i64>, Response> {
    match v.map(parse_time) {
        Some(None) => Err(err(StatusCode::BAD_REQUEST, &format!("{name}: use an ISO 8601 time or unix seconds"), None)),
        Some(t) => Ok(t),
        None => Ok(None),
    }
}

fn found_now_json(f: &Found) -> Value {
    json!({
        "raw": f.raw, "artist": f.artist, "title": f.title, "is_song": f.is_song,
        "album": f.album, "art_url": f.art_url,
        "since": iso(f.at), "checked_at": iso(f.checked_at),
    })
}

/// Stations playing a matching title now: monitored stations, and others
/// someone asked about recently. Never starts a check.
async fn search_now(State(st): State<Arc<AppState>>, Query(q): Query<SearchQuery>) -> Response {
    let query = match q.fts() {
        Ok(f) => f,
        Err(e) => return e,
    };
    // A monitored station is checked at least every tier 2 interval; allow
    // one missed check before its title stops counting as "now".
    let within = 2 * st.cfg.tier2_interval.as_secs() as i64;
    let found = match st.db.search_now(query, now_ts() - within, !q.all.unwrap_or(false), q.limit()).await {
        Ok(f) => f,
        Err(e) => return internal(e),
    };
    let w = st.watched.read().await;
    let stations: Vec<Value> = found
        .iter()
        .map(|f| json!({ "stationuuid": f.uuid, "name": f.name, "monitored": w.contains_key(&f.uuid), "now": found_now_json(f) }))
        .collect();
    ok(json!({ "seen_within_s": within, "stations": stations }), 30)
}

/// Everything the monitored stations are playing now (songs only), the most
/// recently started first, with enough of each station to show and play it.
async fn on_air(State(st): State<Arc<AppState>>) -> Response {
    let within = 2 * st.cfg.tier2_interval.as_secs() as i64;
    let found = match st.db.on_air(now_ts() - within).await {
        Ok(f) => f,
        Err(e) => return internal(e),
    };
    let stations: Vec<Value> = found
        .iter()
        .map(|(s, f)| {
            let mut v = station_json(s);
            v["url"] = json!(s.url);
            v["now"] = found_now_json(f);
            v
        })
        .collect();
    ok(json!({ "seen_within_s": within, "stations": stations }), 60)
}

/// Matching plays from history (monitored stations), newest first.
async fn search_plays(State(st): State<Arc<AppState>>, Query(q): Query<SearchQuery>) -> Response {
    let query = match q.fts() {
        Ok(f) => f,
        Err(e) => return e,
    };
    let (before, since) = match (time_param("before", q.before.as_deref()), time_param("since", q.since.as_deref())) {
        (Ok(b), Ok(s)) => (b, s),
        (Err(e), _) | (_, Err(e)) => return e,
    };
    let found = match st.db.search_plays(query, before, since, !q.all.unwrap_or(false), q.limit()).await {
        Ok(f) => f,
        Err(e) => return internal(e),
    };
    let w = st.watched.read().await;
    let plays: Vec<Value> = found
        .iter()
        .map(|f| json!({
            "stationuuid": f.uuid, "name": f.name, "monitored": w.contains_key(&f.uuid),
            "started_at": iso(f.at), "raw": f.raw, "artist": f.artist, "title": f.title, "is_song": f.is_song,
            "album": f.album, "art_url": f.art_url,
        }))
        .collect();
    ok(json!({ "history_days": st.cfg.history_days, "plays": plays }), 60)
}

/// Matching plays read from history per search: enough for every station
/// that played a song this week, few enough to stay a fast, bounded read.
const STATION_SEARCH_SCAN: u32 = 5000;

/// Stations by what they play, one per station: playing a match now first,
/// then the ones that played one, latest first. Each says how many of its
/// plays match, the latest of them, and what it is playing now.
async fn search_stations(State(st): State<Arc<AppState>>, Query(q): Query<SearchQuery>) -> Response {
    let query = match q.fts() {
        Ok(f) => f,
        Err(e) => return e,
    };
    let within = 2 * st.cfg.tier2_interval.as_secs() as i64;
    let (found, capped) = match st.db.search_stations(query, now_ts() - within, !q.all.unwrap_or(false), STATION_SEARCH_SCAN, q.limit()).await {
        Ok(f) => f,
        Err(e) => return internal(e),
    };
    let w = st.watched.read().await;
    let stations: Vec<Value> = found
        .iter()
        .map(|m| {
            json!({
                "stationuuid": m.uuid, "name": m.name, "monitored": w.contains_key(&m.uuid),
                "on_air": m.on_air,
                "plays": m.plays,
                "last_played": m.last.as_ref().map(|f| json!({
                    "raw": f.raw, "artist": f.artist, "title": f.title, "is_song": f.is_song, "started_at": iso(f.at),
                    "album": f.album, "art_url": f.art_url,
                })),
                "now": m.now.as_ref().map(found_now_json),
            })
        })
        .collect();
    ok(json!({ "seen_within_s": within, "history_days": st.cfg.history_days, "plays_complete": !capped, "stations": stations }), 30)
}

async fn stats(State(st): State<Arc<AppState>>) -> Response {
    match stats_json(&st).await {
        Ok(v) => ok(v, 60),
        Err(e) => e,
    }
}

/// `/json/stats`; the admin overview shows it too.
pub(crate) async fn stats_json(st: &Arc<AppState>) -> Result<Value, Response> {
    let t = now_ts();
    let db = st.db.stats(t).await.map_err(internal)?;
    let sched = crate::scheduler::summary(st).await;
    let [tier1, tier2, tier3] = sched.tiers;
    let candidates = st.candidates.read().await.len();
    let (ips, banned) = st.limiter.tracked();
    let s = &st.stats;
    let uptime = st.started.elapsed().as_secs();
    let meters = [("streams", &s.stream_bytes), ("platforms", &s.platform_bytes), ("status_pages", &s.status_bytes), ("radio_browser", &st.rb.bytes), ("responses", &s.response_bytes)];
    let round = |v: f64, d: i32| (v * 10f64.powi(d)).round() / 10f64.powi(d);
    let mut bandwidth = serde_json::Map::new();
    // What the service itself counted, per source: payload only.
    for (name, m) in meters {
        bandwidth.insert(name.into(), json!({ "total_bytes": m.total(), "last_hour_bytes": m.last_hour(t) }));
    }
    // The network interfaces (in a container: this service's traffic), which
    // also include protocol overhead and audio a stream sent before we closed
    // it. They give the estimate when available.
    let net = crate::metrics::net_bytes();
    let net_hour = s.net.last_hour(t);
    bandwidth.insert("network".into(), match (net, net_hour) {
        (Some((rx, tx)), Some((hrx, htx, secs))) => json!({
            "rx_bytes": rx, "tx_bytes": tx, "last_hour_rx_bytes": hrx, "last_hour_tx_bytes": htx, "last_hour_covers_s": secs,
        }),
        _ => Value::Null,
    });
    let (hour_bytes, secs, source) = match net_hour {
        Some((rx, tx, secs)) if secs >= 60 => (rx + tx, secs, "network"),
        // Right after a start, "last hour" covers only the time since then.
        _ => (meters.iter().map(|(_, m)| m.last_hour(t)).sum(), uptime.clamp(60, 3600) as i64, "counters"),
    };
    let rate = hour_bytes as f64 / secs as f64;
    bandwidth.insert("last_hour_mbit_s".into(), json!(round(rate * 8.0 / 1e6, 3)));
    bandwidth.insert("estimated_gb_per_month".into(), json!(round(rate * 86_400.0 * 30.0 / 1e9, 1)));
    bandwidth.insert("estimate_from".into(), json!(source));
    let cpu = crate::metrics::cpu_seconds();
    let process = json!({
        "cpu_seconds": cpu.map(|c| round(c, 2)),
        "cpu_percent_1m": s.cpu.percent().map(|p| round(p, 2)),
        "cpu_percent_avg": cpu.map(|c| round(c / uptime.max(1) as f64 * 100.0, 2)),
        "cpu_limit": crate::metrics::cpu_limit(),
        "rss_bytes": crate::metrics::rss_bytes(),
        "memory_limit_bytes": crate::metrics::memory_limit_bytes(),
        "db_bytes": crate::metrics::db_bytes(&st.cfg.db_path),
    });
    Ok(json!({
        "version": env!("CARGO_PKG_VERSION"),
        "uptime_s": uptime,
        "monitored": tier1 + tier2 + tier3, "tier1": tier1, "tier2": tier2, "tier3": tier3,
        "candidates": candidates, "duplicate_candidates": st.same_stream.read().unwrap_or_else(|e| e.into_inner()).len(), "title_sources": sched.sources,
        "servers_with_status_page": st.servers.lock().unwrap_or_else(|e| e.into_inner()).values().filter(|s| s.kind.is_some()).count(),
        "platform_checks": s.platform_checks.load(Ordering::Relaxed),
        "check_budget_per_h": st.check_budget(), "expected_checks_per_h": sched.checks_per_h.round(),
        "tier1_interval_s": st.cfg.tier1_interval.as_secs(), "tier2_interval_s": st.cfg.tier2_interval.as_secs(),
        "tier2_after_s": st.cfg.tier2_after.as_secs(), "tier3_interval_s": st.cfg.tier3_interval.as_secs(),
        "tier3_after_s": st.cfg.tier3_after.as_secs(), "ondemand_cache_s": st.cfg.ondemand_cache.as_secs(),
        "checks_last_hour": db.checks_last_hour, "plays_stored": db.plays_stored, "stations_known": db.stations_known,
        "scheduled_checks": s.scheduled_checks.load(Ordering::Relaxed),
        "live_checks": s.live_checks.load(Ordering::Relaxed),
        "live_denied": s.live_denied.load(Ordering::Relaxed),
        "rate_limited": s.rate_limited.load(Ordering::Relaxed),
        "clients_tracked": ips, "clients_blocked": banned,
        "bandwidth": bandwidth,
        "process": process,
    }))
}

async fn index() -> impl IntoResponse {
    (
        [(header::CACHE_CONTROL, "public, max-age=3600")],
        Html(include_str!("index.html")),
    )
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn trusts_cloudflare_header_only_from_cloudflare() {
        let cfg = crate::config::Config::from_env();
        let peer: SocketAddr = "172.18.0.2:5000".parse().unwrap(); // NPM container
        let h = |real: &str, cf: &str| {
            let mut m = HeaderMap::new();
            m.insert("x-real-ip", real.parse().unwrap());
            m.insert("cf-connecting-ip", cf.parse().unwrap());
            m
        };
        // Through Cloudflare: the visitor's address.
        assert_eq!(client_ip(&cfg, &h("172.70.1.1", "203.0.113.9"), peer), "203.0.113.9".parse::<IpAddr>().unwrap());
        // Straight to the server with a forged header: the real connecting address.
        assert_eq!(client_ip(&cfg, &h("198.51.100.7", "203.0.113.9"), peer), "198.51.100.7".parse::<IpAddr>().unwrap());
        // No proxy header: the TCP peer.
        assert_eq!(client_ip(&cfg, &HeaderMap::new(), peer), peer.ip());
        // Proxy header turned off (RADIO_PROXY_IP_HEADER=): the TCP peer, even if the header is sent.
        let direct = crate::config::Config { proxy_ip_header: String::new(), ..crate::config::Config::from_env() };
        assert_eq!(client_ip(&direct, &h("198.51.100.7", "203.0.113.9"), peer), peer.ip());
        // ...and Cloudflare's header still counts only when the peer is Cloudflare.
        let cf_peer: SocketAddr = "172.70.1.1:443".parse().unwrap();
        assert_eq!(client_ip(&direct, &h("198.51.100.7", "203.0.113.9"), cf_peer), "203.0.113.9".parse::<IpAddr>().unwrap());
    }
}
