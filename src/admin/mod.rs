//! The admin pages (`/admin`), for the operator only: GitHub sign-in
//! (`auth.rs`), a JSON API under `/admin/api`, and a static page with no
//! build step (`index.html`, `app.js`, `app.css`, compiled in).
//!
//! Exists only when `Config::admin_enabled`. Every response is
//! `Cache-Control: private, no-store` so Cloudflare never keeps one, and
//! every change (POST) needs the session's CSRF token in `x-csrf`.

pub mod auth;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{ConnectInfo, Path, Query, Request, State};
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{Html, IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::api::{err, internal, valid_uuid};
use crate::ratelimit::{Kind, Verdict};
use crate::scheduler::{Candidate, Watched};
use crate::{iso, now_ts, AppState};

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' https: http: data:; connect-src 'self'; base-uri 'none'; form-action 'self'; frame-ancestors 'none'";

pub fn router(st: Arc<AppState>) -> Router<Arc<AppState>> {
    Router::new()
        .route("/admin", get(page))
        .route("/admin/", get(|| async { Redirect::to("/admin") }))
        .route("/admin/app.js", get(|| async { asset("text/javascript; charset=utf-8", include_str!("app.js")) }))
        .route("/admin/app.css", get(|| async { asset("text/css; charset=utf-8", include_str!("app.css")) }))
        .route("/admin/login", get(auth::login))
        .route("/admin/callback", get(auth::callback))
        .route("/admin/logout", post(auth::logout))
        .route("/admin/api/me", get(me))
        .route("/admin/api/overview", get(overview))
        .route("/admin/api/stations", get(stations))
        .route("/admin/api/stations/{uuid}", get(station))
        .route("/admin/api/stations/{uuid}/probe", post(probe))
        .route("/admin/api/stations/{uuid}/check", post(check_now))
        .route("/admin/api/stations/{uuid}/mode", post(set_mode))
        .route("/admin/api/titles", get(titles))
        .route("/admin/api/classify", get(classify))
        .route("/admin/api/blocklist", post(blocklist))
        .route("/admin/api/traffic", get(traffic))
        .route("/admin/api/unban", post(unban))
        .route("/admin/api/controls", get(controls))
        .route("/admin/api/budget", post(budget))
        .route("/admin/api/refresh-top", post(refresh_top))
        .route("/admin/api/logs", get(logs))
        .route("/admin/api/events", get(events))
        .layer(middleware::from_fn_with_state(st, guard))
}

fn asset(ctype: &'static str, body: &'static str) -> Response {
    ([(header::CONTENT_TYPE, ctype)], body).into_response()
}

/// Paths that answer without a session.
fn open(path: &str) -> bool {
    matches!(path, "/admin" | "/admin/" | "/admin/login" | "/admin/callback" | "/admin/app.css")
}

/// Signed in, or only the open paths (rate limited like the public API).
/// Changes need the CSRF token. Sets the headers every admin response gets.
async fn guard(State(st): State<Arc<AppState>>, ConnectInfo(peer): ConnectInfo<SocketAddr>, mut req: Request, next: Next) -> Response {
    let mut r = match auth::session(&st, req.headers()) {
        Some(s) => {
            let reads = req.method() == Method::GET || req.method() == Method::HEAD;
            let token_ok = req
                .headers()
                .get("x-csrf")
                .is_some_and(|v| auth::same(v.as_bytes(), s.csrf.as_bytes()));
            if !reads && !token_ok {
                err(StatusCode::FORBIDDEN, "missing or wrong CSRF token", None)
            } else {
                req.extensions_mut().insert(s);
                next.run(req).await
            }
        }
        None => {
            let ip = crate::api::client_ip(&st.cfg, req.headers(), peer);
            let path = req.uri().path().to_string();
            match st.limiter.check(ip, Kind::Request) {
                Verdict::Limited(s) | Verdict::Banned(s) => err(StatusCode::TOO_MANY_REQUESTS, "too many requests", Some(s)),
                Verdict::Allow if open(&path) => next.run(req).await,
                Verdict::Allow if path.starts_with("/admin/api/") => err(StatusCode::UNAUTHORIZED, "sign in first", None),
                Verdict::Allow => Redirect::to("/admin").into_response(),
            }
        }
    };
    let h = r.headers_mut();
    h.insert(header::CACHE_CONTROL, HeaderValue::from_static("private, no-store"));
    h.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(CSP));
    h.insert(header::X_FRAME_OPTIONS, HeaderValue::from_static("DENY"));
    h.insert(header::REFERRER_POLICY, HeaderValue::from_static("no-referrer"));
    h.insert("x-content-type-options", HeaderValue::from_static("nosniff"));
    h.insert("x-robots-tag", HeaderValue::from_static("noindex"));
    r
}

async fn page(State(st): State<Arc<AppState>>, headers: HeaderMap) -> Response {
    match auth::session(&st, &headers) {
        Some(_) => Html(include_str!("index.html")).into_response(),
        None => Html(login_page(None, false)).into_response(),
    }
}

fn escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;").replace('"', "&quot;").replace('\'', "&#39;")
}

/// `pick_account`: after a refusal, let the user choose another GitHub account.
pub fn login_page(message: Option<&str>, pick_account: bool) -> String {
    let msg = message.map(|m| format!("<p class=\"error\">{}</p>", escape(m))).unwrap_or_default();
    let (href, label) = if pick_account { ("/admin/login?pick=1", "Use another GitHub account") } else { ("/admin/login", "Log in with GitHub") };
    format!(
        "<!DOCTYPE html><html lang=\"en\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width, initial-scale=1\">\
         <meta name=\"robots\" content=\"noindex\"><link rel=\"icon\" href=\"data:,\"><title>Sign in · Radio API admin</title><link rel=\"stylesheet\" href=\"/admin/app.css\"></head>\
         <body class=\"login\"><main><h1>Radio API admin</h1>{msg}<p><a class=\"button\" href=\"{href}\">{label}</a></p></main></body></html>"
    )
}

// ---------- helpers ----------

type ApiResult = Result<Json<Value>, Response>;

fn ago(t: i64, now: i64) -> Value {
    if t <= 0 { Value::Null } else { json!(now - t) }
}

fn watched_json(x: &Watched, cfg: &crate::config::Config, now: i64) -> Value {
    json!({
        "rank": x.rank,
        "tier": x.tier(cfg, now),
        "tier3_reason": x.tier3_reason(cfg, now),
        "source": x.source.name(),
        "next_in_s": x.next_at - now,
        "status_in_s": (x.source != crate::platforms::Source::Icy).then_some(x.status_at - now),
        "fails": x.fails,
        "platform_fails": x.platform_fails,
        "checks_per_h": (x.rate * 10.0).round() / 10.0,
        "expected_per_h": (x.expected(cfg, now) * 10.0).round() / 10.0,
        "running": x.running,
        "titled": x.titled,
        "last_change_ago_s": ago(x.last_change_at, now),
        "last_title_ago_s": ago(x.last_title_at, now),
    })
}

fn mode_of(st: &AppState, uuid: &str) -> Option<&'static str> {
    let o = st.overrides();
    if o.pinned.contains_key(uuid) {
        Some("pin")
    } else if o.excluded.contains(uuid) {
        Some("exclude")
    } else {
        None
    }
}

fn check_uuid(uuid: &str) -> Result<String, Response> {
    if valid_uuid(uuid) { Ok(uuid.to_ascii_lowercase()) } else { Err(err(StatusCode::BAD_REQUEST, "invalid station uuid", None)) }
}

/// The station's details: stored, or from Radio Browser (then stored).
async fn station_details(st: &Arc<AppState>, uuid: &str) -> Result<crate::db::Station, Response> {
    if let Some(s) = st.db.station(uuid.to_string()).await.map_err(internal)? {
        return Ok(s);
    }
    match st.rb.by_uuid(uuid).await {
        Ok(Some(rb)) => {
            st.db.save_station(rb, now_ts()).await.map_err(internal)?;
            st.db.station(uuid.to_string()).await.map_err(internal)?.ok_or_else(|| internal("station vanished"))
        }
        Ok(None) => Err(err(StatusCode::NOT_FOUND, "station not found in Radio Browser", None)),
        Err(e) => Err(err(StatusCode::BAD_GATEWAY, &format!("Radio Browser: {e}"), None)),
    }
}

// ---------- read ----------

async fn me(axum::Extension(s): axum::Extension<auth::Session>) -> Json<Value> {
    Json(json!({ "email": s.email, "csrf": s.csrf, "expires_at": iso(s.expires_at), "version": env!("CARGO_PKG_VERSION") }))
}

async fn overview(State(st): State<Arc<AppState>>) -> ApiResult {
    let stats = crate::api::stats_json(&st).await?;
    let t = now_ts();
    let o = &st.ops;
    let alerts: Vec<Value> = o.logs.newest(8, |l| l.level == "WARN" || l.level == "ERROR").into_iter().map(|(_, l)| json!(l)).collect();
    let events: Vec<Value> = o.events.newest(12, |_| true).into_iter().map(|(_, e)| json!(e)).collect();
    let overrides = {
        let ov = st.overrides();
        json!({ "pinned": ov.pinned.len(), "excluded": ov.excluded.len(), "budget": ov.budget })
    };
    Ok(Json(json!({
        "stats": stats,
        "series": {
            "requests": o.requests.per_minute(t),
            "limited": o.limited.per_minute(t),
            "checks": o.checks.per_minute(t),
            "check_failures": o.check_failures.per_minute(t),
            "stream_bytes": st.stats.stream_bytes.per_minute(t),
            "response_bytes": st.stats.response_bytes.per_minute(t),
        },
        "ondemand": o.outcomes(),
        "alerts": alerts,
        "events": events,
        "overrides": overrides,
    })))
}

async fn stations(State(st): State<Arc<AppState>>) -> ApiResult {
    let t = now_ts();
    let cands = st.candidates.read().await.clone();
    let watched: HashMap<String, Value> = st.watched.read().await.iter().map(|(u, x)| (u.clone(), watched_json(x, &st.cfg, t))).collect();
    let (pinned, excluded) = {
        let o = st.overrides();
        (o.pinned.clone(), o.excluded.clone())
    };
    // Candidates in rank order, then pinned stations from outside the list.
    let mut list: Vec<(Option<usize>, Candidate)> = cands.into_iter().enumerate().map(|(i, c)| (Some(i + 1), c)).collect();
    let known: std::collections::HashSet<String> = list.iter().map(|(_, c)| c.uuid.clone()).collect();
    list.extend(pinned.values().filter(|c| !known.contains(&c.uuid)).map(|c| (None, c.clone())));
    let rows = st.db.admin_rows(list.iter().map(|(_, c)| c.uuid.clone()).collect(), t).await.map_err(internal)?;
    let same = st.same_stream.read().unwrap_or_else(|e| e.into_inner()).clone();
    let by_uuid: HashMap<&str, (Option<usize>, &str)> = list.iter().map(|(r, c)| (c.uuid.as_str(), (*r, c.name.as_str()))).collect();
    let out: Vec<Value> = list
        .iter()
        .map(|(rank, c)| {
            let row = rows.get(&c.uuid).cloned().unwrap_or_default();
            let same_as = same.get(&c.uuid).map(|k| {
                let (r, n) = by_uuid.get(k.as_str()).copied().unwrap_or((None, ""));
                json!({ "uuid": k, "name": n, "rank": r })
            });
            json!({
                "uuid": c.uuid, "name": c.name, "rank": rank, "same_as": same_as,
                "mode": if pinned.contains_key(&c.uuid) { Some("pin") } else if excluded.contains(&c.uuid) { Some("exclude") } else { None },
                "watched": watched.get(&c.uuid),
                "row": row,
                "platform": crate::platforms::detect(&c.url).name(),
            })
        })
        .collect();
    Ok(Json(json!({ "now": t, "stations": out })))
}

async fn station(State(st): State<Arc<AppState>>, Path(uuid): Path<String>) -> ApiResult {
    let uuid = check_uuid(&uuid)?;
    let t = now_ts();
    let s = st.db.station(uuid.clone()).await.map_err(internal)?;
    let w = st.watched.read().await.get(&uuid).map(|x| watched_json(x, &st.cfg, t));
    let now = st.db.now(uuid.clone()).await.map_err(internal)?;
    let info = st.db.stream_info(uuid.clone()).await.map_err(internal)?;
    let checks = st.db.last_checks(uuid.clone(), 100).await.map_err(internal)?;
    let uptime = st.db.uptime(uuid.clone(), t).await.map_err(internal)?;
    let plays = st.db.history(uuid.clone(), 100, None, false).await.map_err(internal)?;
    let listeners = st.db.listeners(uuid.clone()).await.map_err(internal)?;
    let name = s.as_ref().map(|s| s.name.clone()).unwrap_or_default();
    let icy_name = info.as_ref().and_then(|i| i["icy_name"].as_str()).unwrap_or_default().to_string();
    // Each title as the current rules see it, which may differ from when it
    // was stored: `classify`, then the repetition rule over the history shown.
    let repeat = st.repeat();
    let times: Vec<(&str, i64)> = plays.iter().map(|p| (p.raw.as_str(), p.started_at)).collect();
    let explain = |raw: &str, at: i64| {
        let (cl, why) = st.classify(raw, &[&name, &icy_name]);
        if cl.is_song && repeated_in(&times, raw, at, repeat) {
            return json!({ "is_song": false, "artist": null, "title": raw, "reason": "repeated", "doubt": null });
        }
        json!({ "is_song": cl.is_song, "artist": cl.artist, "title": cl.title, "reason": why, "doubt": crate::icy::doubt(&cl) })
    };
    let plays: Vec<Value> = plays
        .iter()
        .map(|p| json!({ "at": p.started_at, "raw": p.raw, "artist": p.artist, "title": p.title, "is_song": p.is_song, "now_rules": explain(&p.raw, p.started_at) }))
        .collect();
    let now_json = now.as_ref().map(|n| {
        json!({ "raw": n.raw, "artist": n.artist, "title": n.title, "is_song": n.is_song, "since": n.since, "checked_at": n.checked_at,
                "album": n.album, "art_url": n.art_url, "now_rules": n.raw.as_deref().map(|r| explain(r, n.since)) })
    });
    let events: Vec<Value> = st.ops.events.newest(50, |e| e.uuid == uuid).into_iter().map(|(_, e)| json!(e)).collect();
    // Duplicates (dupes.rs): which candidate is checked for this stream, or which are answered from this one.
    let (same_as, duplicates) = {
        let same = st.same_stream.read().unwrap_or_else(|e| e.into_inner());
        (same.get(&uuid).cloned(), same.iter().filter(|(_, k)| **k == uuid).map(|(u, _)| u.clone()).collect::<Vec<_>>())
    };
    let mut linked = duplicates.clone();
    linked.extend(same_as.clone());
    let names: HashMap<String, Option<String>> = st.db.now_many(linked).await.map_err(internal)?.into_iter().map(|(u, n, _)| (u, n)).collect();
    let named = |u: &String| json!({ "uuid": u, "name": names.get(u).cloned().flatten() });
    let same_as = same_as.as_ref().map(named);
    let duplicates: Vec<Value> = duplicates.iter().map(named).collect();
    if s.is_none() && w.is_none() && now.is_none() {
        return Err(err(StatusCode::NOT_FOUND, "nothing known about this station yet; probe it or pin it", None));
    }
    Ok(Json(json!({
        "now_ts": t,
        "uuid": uuid,
        "station": s,
        "platform": s.as_ref().map(|s| crate::platforms::detect(&s.url).name()),
        "mode": mode_of(&st, &uuid),
        "same_as": same_as,
        "duplicates": duplicates,
        "watched": w,
        "now": now_json,
        "stream": info,
        "uptime": uptime,
        "listeners": listeners.map(|(c, p, src, at)| json!({ "current": c, "peak": p, "source": src, "at": at })),
        "checks": checks,
        "plays": plays,
        "events": events,
    })))
}

async fn titles(State(st): State<Arc<AppState>>) -> ApiResult {
    let take = |r: &crate::ops::Ring<crate::ops::TitleSample>| -> Vec<Value> { r.newest(300, |_| true).into_iter().map(|(_, x)| json!(x)).collect() };
    Ok(Json(json!({
        "rejected": take(&st.ops.rejected),
        "doubtful": take(&st.ops.doubtful),
        "builtin": crate::icy::NOT_SONGS,
        "custom": st.overrides().blocklist,
    })))
}

#[derive(Deserialize)]
struct ClassifyQuery {
    raw: String,
    #[serde(default)]
    name: String,
}

async fn classify(State(st): State<Arc<AppState>>, Query(q): Query<ClassifyQuery>) -> Json<Value> {
    let (cl, why) = st.classify(&q.raw, &[&q.name]);
    Json(json!({ "is_song": cl.is_song, "artist": cl.artist, "title": cl.title, "reason": why, "doubt": crate::icy::doubt(&cl) }))
}

async fn traffic(State(st): State<Arc<AppState>>) -> ApiResult {
    let t = now_ts();
    let wanted = st.ops.most_wanted(50);
    let names = st.db.now_many(wanted.iter().map(|(u, _)| u.clone()).collect()).await.map_err(internal)?;
    let names: HashMap<String, Option<String>> = names.into_iter().map(|(u, n, _)| (u, n)).collect();
    let watched = st.watched.read().await;
    let wanted: Vec<Value> = wanted
        .iter()
        .map(|(u, w)| json!({ "uuid": u, "name": names.get(u).cloned().flatten(), "count": w.count, "last_ago_s": t - w.last_at, "monitored": watched.contains_key(u), "mode": mode_of(&st, u) }))
        .collect();
    let (tracked, banned) = st.limiter.tracked();
    Ok(Json(json!({
        "series": { "requests": st.ops.requests.per_minute(t), "limited": st.ops.limited.per_minute(t) },
        "routes": st.ops.routes(),
        "ondemand": st.ops.outcomes(),
        "clients": st.limiter.top(50),
        "tracked": tracked,
        "banned": banned,
        "wanted": wanted,
        "limits": {
            "per_ip_per_min": st.cfg.rate_per_ip_per_min, "ondemand_per_ip_per_min": st.cfg.ondemand_per_ip_per_min,
            "ondemand_global_per_min": st.cfg.ondemand_global_per_min, "ban_after_rejects": st.cfg.ban_after_rejects,
            "ban_duration_s": st.cfg.ban_duration.as_secs(),
        },
    })))
}

async fn controls(State(st): State<Arc<AppState>>) -> ApiResult {
    let (pinned, excluded, blocklist, budget) = {
        let o = st.overrides();
        (o.pinned.values().cloned().collect::<Vec<_>>(), o.excluded.iter().cloned().collect::<Vec<_>>(), o.blocklist.clone(), o.budget)
    };
    let excluded_names = st.db.now_many(excluded).await.map_err(internal)?;
    let sched = crate::scheduler::summary(&st).await;
    Ok(Json(json!({
        "budget": { "config": st.cfg.check_budget_per_h, "override": budget, "effective": st.check_budget(), "expected": sched.checks_per_h.round() },
        "pinned": pinned.iter().map(|c| json!({ "uuid": c.uuid, "name": c.name })).collect::<Vec<_>>(),
        "excluded": excluded_names.iter().map(|(u, n, _)| json!({ "uuid": u, "name": n })).collect::<Vec<_>>(),
        "blocklist": blocklist,
        "config": format!("{:#?}", st.cfg),
    })))
}

#[derive(Deserialize)]
struct LogsQuery {
    level: Option<String>,
    q: Option<String>,
    limit: Option<usize>,
}

async fn logs(State(st): State<Arc<AppState>>, Query(q): Query<LogsQuery>) -> Json<Value> {
    let rank = |l: &str| match l {
        "ERROR" => 4,
        "WARN" => 3,
        "INFO" => 2,
        "DEBUG" => 1,
        _ => 0,
    };
    let min = rank(&q.level.unwrap_or_default().to_ascii_uppercase());
    let needle = q.q.unwrap_or_default().to_lowercase();
    let lines: Vec<Value> = st
        .ops
        .logs
        .newest(q.limit.unwrap_or(500).min(crate::ops::LOG_LINES), |l| {
            rank(l.level) >= min && (needle.is_empty() || l.message.to_lowercase().contains(&needle) || l.target.contains(&needle))
        })
        .into_iter()
        .map(|(seq, l)| json!({ "seq": seq, "at": l.at, "level": l.level, "target": l.target, "message": l.message }))
        .collect();
    Json(json!({ "lines": lines }))
}

async fn events(State(st): State<Arc<AppState>>) -> Json<Value> {
    let events: Vec<Value> = st.ops.events.newest(1000, |_| true).into_iter().map(|(_, e)| json!(e)).collect();
    Json(json!({ "events": events }))
}

// ---------- actions ----------

/// Runs one check and shows everything it saw, without saving anything.
async fn probe(State(st): State<Arc<AppState>>, Path(uuid): Path<String>) -> ApiResult {
    let uuid = check_uuid(&uuid)?;
    let s = station_details(&st, &uuid).await?;
    let cfg = &st.cfg;
    let started = std::time::Instant::now();
    let (p, trace) = crate::icy::probe_traced(&st.streams, &s.url, cfg.check_timeout, cfg.max_read_bytes, cfg.allow_private_networks, true).await;
    let elapsed_ms = started.elapsed().as_millis() as u64;
    st.stats.stream_bytes.add(p.bytes, now_ts());
    let icy_name = p.info.as_ref().and_then(|i| i.icy_name.clone()).unwrap_or_default();
    let title = p.title.as_deref().map(|raw| {
        let (cl, why) = st.classify(raw, &[&s.name, &icy_name]);
        json!({ "raw": raw, "is_song": cl.is_song, "artist": cl.artist, "title": cl.title, "reason": why, "doubt": crate::icy::doubt(&cl) })
    });
    let src = crate::platforms::detect(&s.url);
    let platform = if src == crate::platforms::Source::Icy {
        Value::Null
    } else {
        let mut bytes = 0;
        let res = crate::platforms::fetch(&st.platforms, &src, now_ts(), &mut bytes).await;
        st.stats.platform_bytes.add(bytes, now_ts());
        match res {
            Ok(m) => {
                let cleaned = m.raw.as_deref().map(|raw| {
                    let (cl, why) = st.classify(raw, &[&s.name]);
                    json!({ "is_song": cl.is_song, "artist": cl.artist, "title": cl.title, "reason": why })
                });
                json!({ "source": src.name(), "ok": true, "raw": m.raw, "cleaned": cleaned, "album": m.album, "art_url": m.art_url, "ends_at": m.ends_at, "mount": m.mount, "bytes": bytes })
            }
            Err(e) => json!({ "source": src.name(), "ok": false, "error": e, "bytes": bytes }),
        }
    };
    Ok(Json(json!({
        "url": s.url,
        "ok": p.ok, "http_status": p.http_status, "ttfb_ms": p.ttfb_ms, "error": p.error, "bytes": p.bytes, "elapsed_ms": elapsed_ms,
        "info": p.info, "trace": trace, "title": title, "platform": platform,
    })))
}

/// A monitored station is checked at the next scheduler tick; any other is
/// checked now (as an on-demand check: status and title, no history).
async fn check_now(State(st): State<Arc<AppState>>, Path(uuid): Path<String>) -> ApiResult {
    let uuid = check_uuid(&uuid)?;
    let t = now_ts();
    if let Some(x) = st.watched.write().await.get_mut(&uuid) {
        x.next_at = t;
        if x.source != crate::platforms::Source::Icy {
            x.status_at = t;
        }
        st.ops.event(&uuid, &x.name, "admin", "check now");
        return Ok(Json(json!({ "scheduled": true })));
    }
    let s = station_details(&st, &uuid).await?;
    let out = crate::check_station(&st, &uuid, &s.name, &s.url, false, true, true).await;
    st.ops.event(&uuid, &s.name, "admin", if out.ok { "checked: ok" } else { "checked: failed" });
    Ok(Json(json!({ "scheduled": false, "ok": out.ok, "title": out.title, "changed": out.changed })))
}

#[derive(Deserialize)]
struct ModeBody {
    /// pin | exclude | none
    mode: String,
}

async fn set_mode(State(st): State<Arc<AppState>>, Path(uuid): Path<String>, Json(b): Json<ModeBody>) -> ApiResult {
    let uuid = check_uuid(&uuid)?;
    let mode: Option<&'static str> = match b.mode.as_str() {
        "pin" => Some("pin"),
        "exclude" => Some("exclude"),
        "none" => None,
        _ => return Err(err(StatusCode::BAD_REQUEST, "mode: pin, exclude or none", None)),
    };
    let s = station_details(&st, &uuid).await?;
    st.db.set_station_mode(uuid.clone(), mode, now_ts()).await.map_err(internal)?;
    {
        let mut o = st.overrides.write().unwrap_or_else(|e| e.into_inner());
        o.pinned.remove(&uuid);
        o.excluded.remove(&uuid);
        match mode {
            Some("pin") => {
                o.pinned.insert(uuid.clone(), Candidate { uuid: uuid.clone(), name: s.name.clone(), url: s.url.clone() });
            }
            Some(_) => {
                o.excluded.insert(uuid.clone());
            }
            None => {}
        }
    }
    st.ops.event(&uuid, &s.name, "admin", match mode {
        Some("pin") => "pinned",
        Some(_) => "excluded",
        None => "pin or exclusion removed",
    });
    tracing::info!("admin: {} {}", s.name, mode.unwrap_or("cleared"));
    // Apply now rather than at the next minute's rebalance.
    let st2 = st.clone();
    tokio::spawn(async move { crate::scheduler::rebalance(&st2).await });
    Ok(Json(json!({ "mode": mode })))
}

#[derive(Deserialize)]
struct BlocklistBody {
    phrase: String,
    #[serde(default)]
    remove: bool,
}

async fn blocklist(State(st): State<Arc<AppState>>, Json(b): Json<BlocklistBody>) -> ApiResult {
    let Some(p) = crate::overrides::phrase(&b.phrase) else {
        return Err(err(StatusCode::BAD_REQUEST, "a phrase of 2 to 100 characters", None));
    };
    st.db.set_blocklist(p.clone(), !b.remove, now_ts()).await.map_err(internal)?;
    let list = {
        let mut o = st.overrides.write().unwrap_or_else(|e| e.into_inner());
        o.blocklist.retain(|x| *x != p);
        if !b.remove {
            o.blocklist.push(p.clone());
            o.blocklist.sort();
        }
        o.blocklist.clone()
    };
    tracing::info!("admin: blocklist {} {p:?}", if b.remove { "removed" } else { "added" });
    Ok(Json(json!({ "blocklist": list })))
}

#[derive(Deserialize)]
struct UnbanBody {
    /// As the traffic page shows it; none: every ban.
    key: Option<String>,
}

async fn unban(State(st): State<Arc<AppState>>, Json(b): Json<UnbanBody>) -> Json<Value> {
    let n = st.limiter.unban(b.key.as_deref());
    tracing::info!("admin: lifted {n} ban(s)");
    Json(json!({ "lifted": n }))
}

#[derive(Deserialize)]
struct BudgetBody {
    /// Checks per hour; none: back to RADIO_CHECK_BUDGET_PER_H.
    value: Option<u32>,
}

async fn budget(State(st): State<Arc<AppState>>, Json(b): Json<BudgetBody>) -> ApiResult {
    if b.value.is_some_and(|v| v > 1_000_000) {
        return Err(err(StatusCode::BAD_REQUEST, "at most 1000000 checks per hour", None));
    }
    st.db.set_setting(crate::overrides::BUDGET_KEY, b.value.map(|v| v.to_string())).await.map_err(internal)?;
    st.overrides.write().unwrap_or_else(|e| e.into_inner()).budget = b.value;
    tracing::info!("admin: check budget {}", b.value.map_or("from config".to_string(), |v| format!("{v}/h")));
    let st2 = st.clone();
    tokio::spawn(async move { crate::scheduler::rebalance(&st2).await });
    Ok(Json(json!({ "effective": st.check_budget() })))
}

async fn refresh_top(State(st): State<Arc<AppState>>) -> Json<Value> {
    tracing::info!("admin: refreshing the top list");
    let st2 = st.clone();
    tokio::spawn(async move { crate::scheduler::refresh_top(&st2, true).await });
    Json(json!({ "started": true }))
}

/// Whether the repetition rule turned down the play of `raw` at `at`, judged
/// from the plays given (`times`: raw and start): a later (or the same) play
/// of it at T with more than `max` plays of it in (T - window, T], `at`
/// among them. That is how `db::apply_title` marks a title and its earlier
/// plays.
fn repeated_in(times: &[(&str, i64)], raw: &str, at: i64, repeat: crate::db::Repeat) -> bool {
    if repeat.max == 0 {
        return false;
    }
    let same: Vec<i64> = times.iter().filter(|(r, _)| *r == raw).map(|(_, t)| *t).collect();
    same.iter().filter(|&&t| t >= at && t - repeat.window_s < at).any(|&t| {
        repeat.too_many(same.iter().filter(|&&u| u <= t && u > t - repeat.window_s).count() as i64)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_plays_are_explained_as_repeated() {
        let r = crate::db::Repeat { max: 3, window_s: 3600 };
        let t = [("S", 4000), ("A", 3500), ("S", 3000), ("S", 2000), ("S", 1000), ("S", 9000)];
        for at in [1000, 2000, 3000, 4000] {
            assert!(repeated_in(&t, "S", at, r), "{at}");
        }
        assert!(!repeated_in(&t, "S", 9000, r), "alone in its hour");
        assert!(!repeated_in(&t, "A", 3500, r));
        assert!(!repeated_in(&t, "S", 1000, crate::db::Repeat::OFF));
    }

    #[test]
    fn login_page_escapes_messages() {
        let p = login_page(Some("<script>x</script>"), false);
        assert!(!p.contains("<script>x"));
        assert!(p.contains("&lt;script&gt;"));
        assert!(login_page(Some("no"), true).contains("/admin/login?pick=1"));
    }

    #[test]
    fn only_sign_in_paths_are_open() {
        for p in ["/admin", "/admin/login", "/admin/callback", "/admin/app.css"] {
            assert!(open(p), "{p}");
        }
        for p in ["/admin/app.js", "/admin/api/me", "/admin/api/stations", "/admin/logout"] {
            assert!(!open(p), "{p}");
        }
    }
}
