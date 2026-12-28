//! SQLite storage. One connection behind a mutex; every call runs on the
//! blocking pool so the async workers never wait on disk.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use rusqlite::{params, Connection, OptionalExtension};
use serde::Serialize;

use crate::icy::{Cleaned, Probe};
use crate::rb::RbStation;

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

const SCHEMA: &str = r#"
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
PRAGMA foreign_keys = OFF;
CREATE TABLE IF NOT EXISTS stations (
    uuid TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    url TEXT NOT NULL,
    homepage TEXT,
    favicon TEXT,
    countrycode TEXT,
    codec TEXT,
    bitrate INTEGER,
    tags TEXT,
    top_rank INTEGER,
    fetched_at INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS stations_top ON stations(top_rank) WHERE top_rank IS NOT NULL;
CREATE TABLE IF NOT EXISTS stream_info (
    uuid TEXT PRIMARY KEY,
    json TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS now (
    uuid TEXT PRIMARY KEY,
    raw TEXT,
    artist TEXT,
    title TEXT,
    is_song INTEGER NOT NULL DEFAULT 0,
    since INTEGER NOT NULL,
    checked_at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS plays (
    id INTEGER PRIMARY KEY,
    uuid TEXT NOT NULL,
    started_at INTEGER NOT NULL,
    raw TEXT NOT NULL,
    artist TEXT,
    title TEXT,
    is_song INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS plays_station ON plays(uuid, started_at DESC);
CREATE INDEX IF NOT EXISTS plays_started ON plays(started_at);
CREATE TABLE IF NOT EXISTS checks (
    uuid TEXT NOT NULL,
    at INTEGER NOT NULL,
    ok INTEGER NOT NULL,
    http_status INTEGER,
    ttfb_ms INTEGER,
    error TEXT
);
CREATE INDEX IF NOT EXISTS checks_station ON checks(uuid, at DESC);
CREATE INDEX IF NOT EXISTS checks_at ON checks(at);
-- Album and cover art per song, from platforms that send them (Triton).
-- Keyed by the cleaned artist and title, so any station playing the song
-- shows them. URLs only; images are never fetched or stored.
CREATE TABLE IF NOT EXISTS track_art (
    artist TEXT NOT NULL COLLATE NOCASE,
    title TEXT NOT NULL COLLATE NOCASE,
    album TEXT,
    art_url TEXT,
    source TEXT NOT NULL,
    seen_at INTEGER NOT NULL,
    PRIMARY KEY (artist, title)
) WITHOUT ROWID;
-- Listener counts from stream servers' status pages (listeners.rs).
CREATE TABLE IF NOT EXISTS listeners (
    uuid TEXT PRIMARY KEY,
    current INTEGER,
    peak INTEGER,
    source TEXT NOT NULL,
    updated_at INTEGER NOT NULL
);

-- Full-text search over artist and title, ignoring case and accents.
-- History: an index over `plays`, kept in sync by triggers on insert and
-- delete. The one update, the repetition rule's (`mark_repeated`), keeps it
-- in step by hand; anything else that changes artist or title must too.
CREATE VIRTUAL TABLE IF NOT EXISTS plays_fts USING fts5(
    artist, title, content = 'plays', content_rowid = 'id', tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS plays_fts_insert AFTER INSERT ON plays BEGIN
    INSERT INTO plays_fts (rowid, artist, title) VALUES (new.id, new.artist, new.title);
END;
CREATE TRIGGER IF NOT EXISTS plays_fts_delete AFTER DELETE ON plays BEGIN
    INSERT INTO plays_fts (plays_fts, rowid, artist, title) VALUES ('delete', old.id, old.artist, old.title);
END;
-- Now playing: one row per station, keyed by uuid (`now` has no stable
-- integer key to share).
CREATE VIRTUAL TABLE IF NOT EXISTS now_fts USING fts5(
    uuid UNINDEXED, artist, title, tokenize = 'unicode61 remove_diacritics 2'
);
CREATE TRIGGER IF NOT EXISTS now_fts_insert AFTER INSERT ON now BEGIN
    INSERT INTO now_fts (uuid, artist, title) VALUES (new.uuid, new.artist, new.title);
END;
CREATE TRIGGER IF NOT EXISTS now_fts_update AFTER UPDATE OF artist, title ON now BEGIN
    DELETE FROM now_fts WHERE uuid = old.uuid;
    INSERT INTO now_fts (uuid, artist, title) VALUES (new.uuid, new.artist, new.title);
END;
CREATE TRIGGER IF NOT EXISTS now_fts_delete AFTER DELETE ON now BEGIN
    DELETE FROM now_fts WHERE uuid = old.uuid;
END;

-- Set on the admin pages (overrides.rs). mode: pin (always monitored) or
-- exclude (never monitored).
CREATE TABLE IF NOT EXISTS admin_stations (
    uuid TEXT PRIMARY KEY,
    mode TEXT NOT NULL,
    at INTEGER NOT NULL
);
-- Extra phrases that are never songs, on top of icy.rs's built-in list.
CREATE TABLE IF NOT EXISTS admin_blocklist (
    phrase TEXT PRIMARY KEY,
    at INTEGER NOT NULL
);
CREATE TABLE IF NOT EXISTS admin_settings (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
"#;

/// Pinned stations are kept like top list ones: `prune` must not delete them.
const NOT_PINNED: &str = "uuid NOT IN (SELECT uuid FROM admin_stations WHERE mode = 'pin')";

#[derive(Debug, Clone, Serialize)]
pub struct Station {
    pub uuid: String,
    pub name: String,
    pub url: String,
    pub homepage: Option<String>,
    pub favicon: Option<String>,
    pub countrycode: Option<String>,
    pub codec: Option<String>,
    pub bitrate: Option<i64>,
    pub tags: Option<String>,
    pub top_rank: Option<i64>,
    pub fetched_at: i64,
}

/// A station's past, as `Db::watch_state` finds it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct WatchState {
    /// When its current title (or lack of one) started.
    pub since: Option<i64>,
    /// The last time a check saw a title.
    pub last_title_at: Option<i64>,
    pub first_check: Option<i64>,
    pub checks: i64,
    /// Checks in the last 3 hours.
    pub checks_3h: i64,
    /// Failed checks in a row, most recent first (at most 10).
    pub fails: u32,
}

#[derive(Debug, Clone, Serialize)]
pub struct Now {
    pub raw: Option<String>,
    pub artist: Option<String>,
    pub title: Option<String>,
    pub is_song: bool,
    pub since: i64,
    pub checked_at: i64,
    pub album: Option<String>,
    pub art_url: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Play {
    pub started_at: i64,
    pub raw: String,
    pub artist: Option<String>,
    pub title: Option<String>,
    pub is_song: bool,
    pub album: Option<String>,
    pub art_url: Option<String>,
}

/// A search result: a play or a now playing row, with its station.
#[derive(Debug, Clone)]
pub struct Found {
    pub uuid: String,
    pub name: Option<String>,
    pub raw: Option<String>,
    pub artist: Option<String>,
    pub title: Option<String>,
    pub is_song: bool,
    /// `plays.started_at` or `now.since`.
    pub at: i64,
    /// `now.checked_at`; 0 for plays.
    pub checked_at: i64,
    pub album: Option<String>,
    pub art_url: Option<String>,
}

/// A station `search_stations` found: whether it plays a match now, how many
/// of its plays match (`plays`), the latest of them, and what it plays now.
#[derive(Debug, Clone)]
pub struct StationMatch {
    pub uuid: String,
    pub name: Option<String>,
    pub on_air: bool,
    pub plays: u32,
    pub last: Option<Found>,
    pub now: Option<Found>,
}

fn found_row(r: &rusqlite::Row) -> rusqlite::Result<Found> {
    Ok(Found {
        uuid: r.get(0)?,
        name: r.get(1)?,
        raw: r.get(2)?,
        artist: r.get(3)?,
        title: r.get(4)?,
        is_song: r.get(5)?,
        at: r.get(6)?,
        checked_at: r.get(7)?,
        album: r.get(8)?,
        art_url: r.get(9)?,
    })
}

#[derive(Debug, Clone, Serialize)]
pub struct Check {
    pub at: i64,
    pub ok: bool,
    pub http_status: Option<i64>,
    pub ttfb_ms: Option<i64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct Uptime {
    pub uptime_24h: Option<f64>,
    pub uptime_7d: Option<f64>,
    pub checks_24h: i64,
}

#[derive(Debug, Clone, Serialize, Default)]
pub struct DbStats {
    pub plays_stored: i64,
    pub checks_last_hour: i64,
    pub stations_known: i64,
}

fn station_row(r: &rusqlite::Row) -> rusqlite::Result<Station> {
    Ok(Station {
        uuid: r.get(0)?,
        name: r.get(1)?,
        url: r.get(2)?,
        homepage: r.get(3)?,
        favicon: r.get(4)?,
        countrycode: r.get(5)?,
        codec: r.get(6)?,
        bitrate: r.get(7)?,
        tags: r.get(8)?,
        top_rank: r.get(9)?,
        fetched_at: r.get(10)?,
    })
}

const STATION_COLS: &str = "uuid, name, url, homepage, favicon, countrycode, codec, bitrate, tags, top_rank, fetched_at";

fn upsert_station(c: &Connection, s: &RbStation, top_rank: Option<i64>, now: i64) -> rusqlite::Result<()> {
    c.execute(
        "INSERT INTO stations (uuid, name, url, homepage, favicon, countrycode, codec, bitrate, tags, top_rank, fetched_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(uuid) DO UPDATE SET name=excluded.name, url=excluded.url, homepage=excluded.homepage,
           favicon=excluded.favicon, countrycode=excluded.countrycode, codec=excluded.codec,
           bitrate=excluded.bitrate, tags=excluded.tags, top_rank=excluded.top_rank, fetched_at=excluded.fetched_at",
        params![s.stationuuid, s.name.trim(), s.stream_url(), none_if_empty(&s.homepage), none_if_empty(&s.favicon),
            none_if_empty(&s.countrycode), none_if_empty(&s.codec), s.bitrate, none_if_empty(&s.tags), top_rank, now],
    )?;
    Ok(())
}

/// The repetition rule (`RADIO_REPEAT_*`): a title a station sent more than
/// `max` times within `window_s` seconds is not a song: a show's name, an ad
/// or a jingle that comes back between songs. `max` 0 turns it off.
#[derive(Debug, Clone, Copy)]
pub struct Repeat {
    pub max: u32,
    pub window_s: i64,
}

impl Repeat {
    pub const OFF: Repeat = Repeat { max: 0, window_s: 0 };

    /// True when `seen` sightings within the window (this one included) are too many.
    pub fn too_many(&self, seen: i64) -> bool {
        self.max > 0 && seen > i64::from(self.max)
    }
}

/// What storing a title did.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Saved {
    /// The title differs from the previous one.
    pub changed: bool,
    /// It was accepted as a song, but repeats too often to be one (`Repeat`).
    pub repeated: bool,
}

/// The station's latest play: raw, artist, title, is_song.
type LastPlay = (String, Option<String>, Option<String>, bool);

fn last_play(c: &Connection, uuid: &str) -> rusqlite::Result<Option<LastPlay>> {
    c.query_row(
        "SELECT raw, artist, title, is_song FROM plays WHERE uuid = ?1 ORDER BY started_at DESC, id DESC LIMIT 1",
        [uuid],
        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
    )
    .optional()
}

fn plays_since(c: &Connection, uuid: &str, raw: &str, since: i64) -> rusqlite::Result<i64> {
    c.query_row(
        "SELECT COUNT(*) FROM plays WHERE uuid = ?1 AND started_at > ?2 AND raw = ?3",
        params![uuid, since, raw],
        |r| r.get(0),
    )
}

/// How many times `raw` is on the air within the window counting this
/// sighting: its plays since `since`, plus one unless the station's latest
/// play is already this title (then this is that play, still going). The
/// stored rule and `/json/classify` both count this way.
fn sightings(c: &Connection, uuid: &str, raw: &str, since: i64) -> rusqlite::Result<i64> {
    let ongoing = last_play(c, uuid)?.is_some_and(|p| p.0 == raw);
    Ok(plays_since(c, uuid, raw, since)? + i64::from(!ongoing))
}

/// A title turned down by the repetition rule, shaped like every other non-song.
fn repeated_title(raw: &str) -> Cleaned {
    Cleaned { artist: None, title: Some(raw.to_string()), is_song: false }
}

/// Updates `now` with a title seen at `now`, and adds a play when it changed
/// (if `record_play`).
///
/// The same title back after a moment without one (an empty metadata block,
/// stale platform data) is the play still going, not a new one: no row is
/// added, and `now` takes that play's verdict.
///
/// A song the station already sent too often within the repeat window is
/// stored as not a song, and so are its earlier plays in the window. Those
/// are the only updates `plays` ever gets; they change `artist` and `title`,
/// so `plays_fts` is updated by hand (it has no update trigger).
fn apply_title(c: &Connection, uuid: &str, raw: Option<&str>, cleaned: Option<Cleaned>, record_play: bool, repeat: Repeat, now: i64) -> rusqlite::Result<Saved> {
    let prev: Option<Option<String>> = c.query_row("SELECT raw FROM now WHERE uuid = ?1", [uuid], |r| r.get(0)).optional()?;
    if prev.as_ref().is_some_and(|p| p.as_deref() == raw) {
        c.execute("UPDATE now SET checked_at = ?2 WHERE uuid = ?1", params![uuid, now])?;
        return Ok(Saved::default());
    }
    let mut cl = cleaned.unwrap_or(Cleaned { artist: None, title: None, is_song: false });
    let mut repeated = false;
    let mut new_play = record_play && raw.is_some();
    if record_play
        && let Some(raw) = raw
    {
        if let Some((_, artist, title, is_song)) = last_play(c, uuid)?.filter(|p| p.0 == raw) {
            new_play = false;
            cl = Cleaned { artist, title, is_song };
        } else if cl.is_song && repeat.max > 0 {
            let since = now - repeat.window_s;
            if repeat.too_many(plays_since(c, uuid, raw, since)? + 1) {
                repeated = true;
                cl = repeated_title(raw);
                mark_repeated(c, uuid, raw, since)?;
            }
        }
    }
    c.execute(
        "INSERT INTO now (uuid, raw, artist, title, is_song, since, checked_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6)
         ON CONFLICT(uuid) DO UPDATE SET raw = excluded.raw, artist = excluded.artist, title = excluded.title,
           is_song = excluded.is_song, since = excluded.since, checked_at = excluded.checked_at",
        params![uuid, raw, cl.artist, cl.title, cl.is_song, now],
    )?;
    if new_play && let Some(raw) = raw {
        c.execute(
            "INSERT INTO plays (uuid, started_at, raw, artist, title, is_song) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![uuid, now, raw, cl.artist, cl.title, cl.is_song],
        )?;
    }
    Ok(Saved { changed: true, repeated })
}

/// The earlier plays of a title the repetition rule turned down, as non-songs
/// (artist none, title the raw text), with `plays_fts` kept in step.
fn mark_repeated(c: &Connection, uuid: &str, raw: &str, since: i64) -> rusqlite::Result<()> {
    let rows: Vec<(i64, Option<String>, Option<String>)> = c
        .prepare("SELECT id, artist, title FROM plays WHERE uuid = ?1 AND started_at > ?2 AND raw = ?3 AND is_song = 1")?
        .query_map(params![uuid, since, raw], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, artist, title) in rows {
        c.execute("INSERT INTO plays_fts (plays_fts, rowid, artist, title) VALUES ('delete', ?1, ?2, ?3)", params![id, artist, title])?;
        c.execute("UPDATE plays SET is_song = 0, artist = NULL, title = ?2 WHERE id = ?1", params![id, raw])?;
        c.execute("INSERT INTO plays_fts (rowid, artist, title) VALUES (?1, NULL, ?2)", params![id, raw])?;
    }
    Ok(())
}

fn none_if_empty(s: &Option<String>) -> Option<&str> {
    s.as_deref().map(str::trim).filter(|s| !s.is_empty())
}

impl Db {
    pub fn open(path: &str) -> rusqlite::Result<Self> {
        if let Some(dir) = std::path::Path::new(path).parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        let c = Connection::open(path)?;
        c.busy_timeout(std::time::Duration::from_secs(5))?;
        let has_search: bool = c
            .query_row("SELECT EXISTS (SELECT 1 FROM sqlite_master WHERE name = 'plays_fts')", [], |r| r.get(0))?;
        c.execute_batch(SCHEMA)?;
        if !has_search {
            // A database from before search existed: index what it already holds.
            c.execute_batch(
                "INSERT INTO plays_fts (plays_fts) VALUES ('rebuild');
                 DELETE FROM now_fts;
                 INSERT INTO now_fts (uuid, artist, title) SELECT uuid, artist, title FROM now;",
            )?;
        }
        Ok(Db(Arc::new(Mutex::new(c))))
    }

    pub async fn call<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        let db = self.0.clone();
        tokio::task::spawn_blocking(move || {
            let mut c = db.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut c)
        })
        .await
        .expect("db task panicked")
    }

    /// Replaces the monitored set with Radio Browser's current top list.
    pub async fn replace_top(&self, list: Vec<RbStation>, now: i64) -> rusqlite::Result<()> {
        self.call(move |c| {
            let tx = c.transaction()?;
            tx.execute("UPDATE stations SET top_rank = NULL WHERE top_rank IS NOT NULL", [])?;
            for (i, s) in list.iter().enumerate() {
                upsert_station(&tx, s, Some(i as i64 + 1), now)?;
            }
            tx.commit()
        })
        .await
    }

    pub async fn save_station(&self, s: RbStation, now: i64) -> rusqlite::Result<()> {
        self.call(move |c| {
            // Keep the top rank, if any: only the daily sync changes it.
            let rank: Option<i64> = c
                .query_row("SELECT top_rank FROM stations WHERE uuid = ?1", [&s.stationuuid], |r| r.get(0))
                .optional()?
                .flatten();
            upsert_station(c, &s, rank, now)
        })
        .await
    }

    pub async fn top_stations(&self) -> rusqlite::Result<Vec<Station>> {
        self.call(|c| {
            let mut st = c.prepare(&format!("SELECT {STATION_COLS} FROM stations WHERE top_rank IS NOT NULL ORDER BY top_rank"))?;
            let rows = st.query_map([], station_row)?;
            rows.collect()
        })
        .await
    }

    /// What the scheduler needs to know about stations it starts to monitor,
    /// so a restart or a re-admission doesn't reset their tiers.
    pub async fn watch_state(&self, uuids: Vec<String>, now: i64) -> rusqlite::Result<HashMap<String, WatchState>> {
        self.call(move |c| {
            let mut recent_n = c.prepare("SELECT COUNT(*) FROM checks WHERE uuid = ?1 AND at > ?2")?;
            let mut now_q = c.prepare("SELECT since, CASE WHEN raw IS NOT NULL THEN checked_at END FROM now WHERE uuid = ?1")?;
            let mut play_q = c.prepare("SELECT MAX(started_at) FROM plays WHERE uuid = ?1")?;
            let mut checks_q = c.prepare("SELECT MIN(at), COUNT(*) FROM checks WHERE uuid = ?1")?;
            let mut recent_q = c.prepare("SELECT ok FROM checks WHERE uuid = ?1 ORDER BY at DESC LIMIT 10")?;
            let mut out = HashMap::with_capacity(uuids.len());
            for u in uuids {
                let (since, titled_at): (Option<i64>, Option<i64>) =
                    now_q.query_row([&u], |r| Ok((r.get(0)?, r.get(1)?))).optional()?.unwrap_or((None, None));
                let played: Option<i64> = play_q.query_row([&u], |r| r.get(0))?;
                let (first_check, checks): (Option<i64>, i64) = checks_q.query_row([&u], |r| Ok((r.get(0)?, r.get(1)?)))?;
                let checks_3h: i64 = recent_n.query_row(params![u, now - 3 * 3600], |r| r.get(0))?;
                let mut fails = 0;
                for ok in recent_q.query_map([&u], |r| r.get::<_, bool>(0))? {
                    if ok? {
                        break;
                    }
                    fails += 1;
                }
                out.insert(u, WatchState { since, last_title_at: titled_at.max(played), first_check, checks, checks_3h, fails });
            }
            Ok(out)
        })
        .await
    }

    pub async fn station(&self, uuid: String) -> rusqlite::Result<Option<Station>> {
        self.call(move |c| {
            c.query_row(&format!("SELECT {STATION_COLS} FROM stations WHERE uuid = ?1"), [uuid], station_row).optional()
        })
        .await
    }

    pub async fn now(&self, uuid: String) -> rusqlite::Result<Option<Now>> {
        self.call(move |c| now_row(c, &uuid)).await
    }

    pub async fn now_many(&self, uuids: Vec<String>) -> rusqlite::Result<Vec<(String, Option<String>, Option<Now>)>> {
        self.call(move |c| {
            uuids
                .into_iter()
                .map(|u| {
                    let name: Option<String> = c.query_row("SELECT name FROM stations WHERE uuid = ?1", [&u], |r| r.get(0)).optional()?;
                    let n = now_row(c, &u)?;
                    Ok((u, name, n))
                })
                .collect()
        })
        .await
    }

    pub async fn stream_info(&self, uuid: String) -> rusqlite::Result<Option<serde_json::Value>> {
        self.call(move |c| {
            let s: Option<String> = c.query_row("SELECT json FROM stream_info WHERE uuid = ?1", [uuid], |r| r.get(0)).optional()?;
            Ok(s.and_then(|s| serde_json::from_str(&s).ok()))
        })
        .await
    }

    /// Stores one check. Says whether the title changed, and whether it
    /// repeats too often to be a song (`Repeat`).
    /// `record_play`: add a history row on change (monitored stations only).
    /// `with_title`: false when another source gives this station's titles;
    /// the check then only records status and stream details.
    #[allow(clippy::too_many_arguments)]
    pub async fn save_check(&self, uuid: String, probe: Probe, cleaned: Option<Cleaned>, record_play: bool, with_title: bool, repeat: Repeat, now: i64) -> rusqlite::Result<Saved> {
        self.call(move |c| {
            let tx = c.transaction()?;
            tx.execute(
                "INSERT INTO checks (uuid, at, ok, http_status, ttfb_ms, error) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                params![uuid, now, probe.ok, probe.http_status, probe.ttfb_ms, probe.error],
            )?;
            let mut saved = Saved::default();
            if probe.ok {
                if let Some(info) = &probe.info {
                    tx.execute(
                        "INSERT INTO stream_info (uuid, json, updated_at) VALUES (?1, ?2, ?3)
                         ON CONFLICT(uuid) DO UPDATE SET json = excluded.json, updated_at = excluded.updated_at",
                        params![uuid, serde_json::to_string(info).unwrap_or_default(), now],
                    )?;
                }
                if with_title {
                    saved = apply_title(&tx, &uuid, probe.title.as_deref(), cleaned, record_play, repeat, now)?;
                }
            }
            tx.commit()?;
            Ok(saved)
        })
        .await
    }

    /// Stores a title read from a platform's metadata (`platforms.rs`), which
    /// says nothing about the stream's status. Says what changed, as `save_check`.
    pub async fn save_title(&self, uuid: String, raw: Option<String>, cleaned: Option<Cleaned>, record_play: bool, repeat: Repeat, now: i64) -> rusqlite::Result<Saved> {
        self.call(move |c| {
            let tx = c.transaction()?;
            let saved = apply_title(&tx, &uuid, raw.as_deref(), cleaned, record_play, repeat, now)?;
            tx.commit()?;
            Ok(saved)
        })
        .await
    }

    /// How many times `raw` is on the air on `uuid` within the window, this
    /// sighting included (`sightings`): what the repetition rule compares.
    pub async fn sightings(&self, uuid: String, raw: String, since: i64) -> rusqlite::Result<i64> {
        self.call(move |c| sightings(c, &uuid, &raw, since)).await
    }

    /// Remembers a song's album and cover art.
    pub async fn save_art(&self, artist: String, title: String, album: Option<String>, art_url: Option<String>, source: &'static str, now: i64) -> rusqlite::Result<()> {
        self.call(move |c| {
            c.execute(
                "INSERT INTO track_art (artist, title, album, art_url, source, seen_at) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                 ON CONFLICT(artist, title) DO UPDATE SET album = COALESCE(excluded.album, album),
                   art_url = COALESCE(excluded.art_url, art_url), source = excluded.source, seen_at = excluded.seen_at",
                params![artist, title, album, art_url, source, now],
            )?;
            Ok(())
        })
        .await
    }

    pub async fn save_listeners(&self, counts: Vec<crate::listeners::Count>, now: i64) -> rusqlite::Result<()> {
        self.call(move |c| {
            let tx = c.transaction()?;
            {
                let mut st = tx.prepare(
                    "INSERT INTO listeners (uuid, current, peak, source, updated_at) VALUES (?1, ?2, ?3, ?4, ?5)
                     ON CONFLICT(uuid) DO UPDATE SET current = excluded.current, peak = excluded.peak,
                       source = excluded.source, updated_at = excluded.updated_at",
                )?;
                for n in &counts {
                    st.execute(params![n.uuid, n.current, n.peak, n.source, now])?;
                }
            }
            tx.commit()
        })
        .await
    }

    /// A station's latest listener count: (current, peak, source, updated_at).
    pub async fn listeners(&self, uuid: String) -> rusqlite::Result<Option<(Option<i64>, Option<i64>, String, i64)>> {
        self.call(move |c| {
            c.query_row("SELECT current, peak, source, updated_at FROM listeners WHERE uuid = ?1", [uuid], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
                .optional()
        })
        .await
    }

    pub async fn history(&self, uuid: String, limit: u32, before: Option<i64>, songs_only: bool) -> rusqlite::Result<Vec<Play>> {
        self.call(move |c| {
            let mut st = c.prepare(
                "SELECT p.started_at, p.raw, p.artist, p.title, p.is_song, a.album, a.art_url FROM plays p
                 LEFT JOIN track_art a ON a.artist = p.artist AND a.title = p.title
                 WHERE p.uuid = ?1 AND p.started_at < ?2 AND (?3 = 0 OR p.is_song = 1)
                 ORDER BY p.started_at DESC LIMIT ?4",
            )?;
            let rows = st.query_map(params![uuid, before.unwrap_or(i64::MAX), songs_only, limit], |r| {
                Ok(Play {
                    started_at: r.get(0)?,
                    raw: r.get(1)?,
                    artist: r.get(2)?,
                    title: r.get(3)?,
                    is_song: r.get(4)?,
                    album: r.get(5)?,
                    art_url: r.get(6)?,
                })
            })?;
            rows.collect()
        })
        .await
    }

    /// Plays matching an FTS5 query (see `search::fts_query`), newest first.
    /// `before` and `since` bound `started_at` (exclusive and inclusive).
    ///
    /// Plays are inserted in time order, so `id` follows `started_at`. Ordering
    /// and bounding by the index's rowid lets FTS5 walk the matches newest
    /// first and stop at `limit`; sorting by `started_at` would read every
    /// match first (hundreds of ms for a common word in 2M plays).
    pub async fn search_plays(&self, query: String, before: Option<i64>, since: Option<i64>, songs_only: bool, limit: u32) -> rusqlite::Result<Vec<Found>> {
        self.call(move |c| {
            // The first play at or after a time: an id bound for it.
            let first_id_at = |t: i64| -> rusqlite::Result<i64> {
                c.query_row(
                    "SELECT COALESCE((SELECT id FROM plays WHERE started_at >= ?1 ORDER BY started_at LIMIT 1), (SELECT COALESCE(MAX(id), 0) + 1 FROM plays))",
                    [t],
                    |r| r.get(0),
                )
            };
            let max_id = match before {
                Some(t) => first_id_at(t)?,
                None => i64::MAX,
            };
            let min_id = match since {
                Some(t) => first_id_at(t)?,
                None => 0,
            };
            let mut st = c.prepare(
                "SELECT p.uuid, s.name, p.raw, p.artist, p.title, p.is_song, p.started_at, 0, a.album, a.art_url
                 FROM plays_fts JOIN plays p ON p.id = plays_fts.rowid LEFT JOIN stations s ON s.uuid = p.uuid
                 LEFT JOIN track_art a ON a.artist = p.artist AND a.title = p.title
                 WHERE plays_fts MATCH ?1 AND plays_fts.rowid < ?2 AND plays_fts.rowid >= ?3
                   AND p.started_at < ?4 AND p.started_at >= ?5 AND (?6 = 0 OR p.is_song = 1)
                 ORDER BY plays_fts.rowid DESC LIMIT ?7",
            )?;
            let rows = st.query_map(
                params![query, max_id, min_id, before.unwrap_or(i64::MAX), since.unwrap_or(0), songs_only, limit],
                found_row,
            )?;
            rows.collect()
        })
        .await
    }

    /// Stations whose now playing matches an FTS5 query and was seen at or
    /// after `seen_since`, most recently started first.
    pub async fn search_now(&self, query: String, seen_since: i64, songs_only: bool, limit: u32) -> rusqlite::Result<Vec<Found>> {
        self.call(move |c| {
            let mut st = c.prepare(
                "SELECT n.uuid, s.name, n.raw, n.artist, n.title, n.is_song, n.since, n.checked_at, a.album, a.art_url
                 FROM now_fts JOIN now n ON n.uuid = now_fts.uuid LEFT JOIN stations s ON s.uuid = n.uuid
                 LEFT JOIN track_art a ON a.artist = n.artist AND a.title = n.title
                 WHERE now_fts MATCH ?1 AND n.checked_at >= ?2 AND (?3 = 0 OR n.is_song = 1)
                 ORDER BY n.since DESC LIMIT ?4",
            )?;
            let rows = st.query_map(params![query, seen_since, songs_only, limit], found_row)?;
            rows.collect()
        })
        .await
    }

    /// Stations by what they play, one row per station: the ones playing a
    /// match now (seen since `seen_since`) first, newest song first, then the
    /// ones that played one, latest play first. Each carries how many of its
    /// plays match, its latest matching play, and what it plays now (any song
    /// seen since `seen_since`, matching or not). History is read newest first
    /// up to `scan` matching plays (see `search_plays`); the bool says whether
    /// that cap was reached, so older plays may be uncounted.
    pub async fn search_stations(&self, query: String, seen_since: i64, songs_only: bool, scan: u32, limit: u32) -> rusqlite::Result<(Vec<StationMatch>, bool)> {
        self.call(move |c| {
            let mut out: Vec<StationMatch> = Vec::new();
            let mut index: std::collections::HashMap<String, usize> = std::collections::HashMap::new();
            let blank = |uuid: &str, name: Option<String>| StationMatch { uuid: uuid.to_string(), name, on_air: false, plays: 0, last: None, now: None };

            let mut st = c.prepare(
                "SELECT n.uuid, s.name, n.raw, n.artist, n.title, n.is_song, n.since, n.checked_at, a.album, a.art_url
                 FROM now_fts JOIN now n ON n.uuid = now_fts.uuid LEFT JOIN stations s ON s.uuid = n.uuid
                 LEFT JOIN track_art a ON a.artist = n.artist AND a.title = n.title
                 WHERE now_fts MATCH ?1 AND n.checked_at >= ?2 AND (?3 = 0 OR n.is_song = 1)
                 ORDER BY n.since DESC",
            )?;
            for f in st.query_map(params![query, seen_since, songs_only], found_row)? {
                let f = f?;
                if index.contains_key(&f.uuid) {
                    continue;
                }
                index.insert(f.uuid.clone(), out.len());
                let mut m = blank(&f.uuid, f.name.clone());
                m.on_air = true;
                m.now = Some(f);
                out.push(m);
            }

            let mut st = c.prepare(
                "SELECT p.uuid, s.name, p.raw, p.artist, p.title, p.is_song, p.started_at, 0, a.album, a.art_url
                 FROM plays_fts JOIN plays p ON p.id = plays_fts.rowid LEFT JOIN stations s ON s.uuid = p.uuid
                 LEFT JOIN track_art a ON a.artist = p.artist AND a.title = p.title
                 WHERE plays_fts MATCH ?1 AND (?2 = 0 OR p.is_song = 1)
                 ORDER BY plays_fts.rowid DESC LIMIT ?3",
            )?;
            let mut scanned = 0u32;
            for f in st.query_map(params![query, songs_only, scan], found_row)? {
                let f = f?;
                scanned += 1;
                let i = match index.get(&f.uuid) {
                    Some(&i) => i,
                    None => {
                        index.insert(f.uuid.clone(), out.len());
                        out.push(blank(&f.uuid, f.name.clone()));
                        out.len() - 1
                    }
                };
                let m = &mut out[i];
                m.plays += 1;
                if m.last.is_none() {
                    // Newest first: the first one seen is the latest.
                    m.last = Some(f);
                }
            }
            out.truncate(limit as usize);

            // What the stations found only in history play now.
            let mut st = c.prepare(
                "SELECT n.uuid, NULL, n.raw, n.artist, n.title, n.is_song, n.since, n.checked_at, a.album, a.art_url
                 FROM now n LEFT JOIN track_art a ON a.artist = n.artist AND a.title = n.title WHERE n.uuid = ?1 AND n.checked_at >= ?2 AND n.is_song = 1",
            )?;
            for m in out.iter_mut().filter(|m| m.now.is_none()) {
                m.now = st.query_row(params![m.uuid, seen_since], found_row).optional()?;
            }
            Ok((out, scanned >= scan))
        })
        .await
    }

    /// What the monitored stations are playing now: songs seen since
    /// `seen_since`, the most recently started first, each with its station.
    pub async fn on_air(&self, seen_since: i64) -> rusqlite::Result<Vec<(Station, Found)>> {
        self.call(move |c| {
            let cols = STATION_COLS.split(", ").map(|col| format!("s.{col}")).collect::<Vec<_>>().join(", ");
            let mut st = c.prepare(&format!(
                "SELECT {cols}, n.uuid, s.name, n.raw, n.artist, n.title, n.is_song, n.since, n.checked_at, a.album, a.art_url
                 FROM stations s JOIN now n ON n.uuid = s.uuid LEFT JOIN track_art a ON a.artist = n.artist AND a.title = n.title
                 WHERE s.top_rank IS NOT NULL AND n.is_song = 1 AND n.checked_at >= ?1
                 ORDER BY n.since DESC"
            ))?;
            let rows = st.query_map([seen_since], |r| {
                let station = station_row(r)?;
                let f = Found {
                    uuid: r.get(11)?,
                    name: r.get(12)?,
                    raw: r.get(13)?,
                    artist: r.get(14)?,
                    title: r.get(15)?,
                    is_song: r.get(16)?,
                    at: r.get(17)?,
                    checked_at: r.get(18)?,
                    album: r.get(19)?,
                    art_url: r.get(20)?,
                };
                Ok((station, f))
            })?;
            rows.collect()
        })
        .await
    }

    pub async fn last_checks(&self, uuid: String, limit: u32) -> rusqlite::Result<Vec<Check>> {
        self.call(move |c| {
            let mut st = c.prepare("SELECT at, ok, http_status, ttfb_ms, error FROM checks WHERE uuid = ?1 ORDER BY at DESC LIMIT ?2")?;
            let rows = st.query_map(params![uuid, limit], |r| {
                Ok(Check { at: r.get(0)?, ok: r.get(1)?, http_status: r.get(2)?, ttfb_ms: r.get(3)?, error: r.get(4)? })
            })?;
            rows.collect()
        })
        .await
    }

    pub async fn uptime(&self, uuid: String, now: i64) -> rusqlite::Result<Uptime> {
        self.call(move |c| {
            let q = |since: i64| -> rusqlite::Result<(Option<f64>, i64)> {
                c.query_row("SELECT AVG(ok), COUNT(*) FROM checks WHERE uuid = ?1 AND at >= ?2", params![uuid, since], |r| Ok((r.get(0)?, r.get(1)?)))
            };
            let (d1, n1) = q(now - 86_400)?;
            let (d7, _) = q(now - 7 * 86_400)?;
            let round = |v: Option<f64>| v.map(|v| (v * 1000.0).round() / 1000.0);
            Ok(Uptime { uptime_24h: round(d1), uptime_7d: round(d7), checks_24h: n1 })
        })
        .await
    }

    pub async fn stats(&self, now: i64) -> rusqlite::Result<DbStats> {
        self.call(move |c| {
            Ok(DbStats {
                plays_stored: c.query_row("SELECT COUNT(*) FROM plays", [], |r| r.get(0))?,
                checks_last_hour: c.query_row("SELECT COUNT(*) FROM checks WHERE at >= ?1", [now - 3600], |r| r.get(0))?,
                stations_known: c.query_row("SELECT COUNT(*) FROM stations", [], |r| r.get(0))?,
            })
        })
        .await
    }

    /// Deletes rows past their retention. Returns (plays, checks) deleted.
    pub async fn prune(&self, history_days: u32, checks_days: u32, now: i64) -> rusqlite::Result<(usize, usize)> {
        self.call(move |c| {
            let p = c.execute("DELETE FROM plays WHERE started_at < ?1", [now - history_days as i64 * 86_400])?;
            let k = c.execute("DELETE FROM checks WHERE at < ?1", [now - checks_days as i64 * 86_400])?;
            // Unmonitored stations nobody asked about for a while.
            let old = now - checks_days as i64 * 86_400;
            c.execute(&format!("DELETE FROM now WHERE checked_at < ?1 AND uuid NOT IN (SELECT uuid FROM stations WHERE top_rank IS NOT NULL) AND {NOT_PINNED}"), [old])?;
            c.execute(&format!("DELETE FROM stream_info WHERE updated_at < ?1 AND uuid NOT IN (SELECT uuid FROM stations WHERE top_rank IS NOT NULL) AND {NOT_PINNED}"), [old])?;
            c.execute(&format!("DELETE FROM stations WHERE fetched_at < ?1 AND top_rank IS NULL AND {NOT_PINNED}"), [old])?;
            // Art for songs no play in history refers to any more.
            c.execute("DELETE FROM track_art WHERE seen_at < ?1", [now - history_days as i64 * 86_400])?;
            // Counts older than a day aren't "now" any more.
            c.execute("DELETE FROM listeners WHERE updated_at < ?1", [now - 86_400])?;
            c.execute_batch("PRAGMA optimize;")?;
            Ok((p, k))
        })
        .await
    }

    /// What is known of these stations' streams, to choose which of a group
    /// of duplicates to check (`dupes::pick`).
    pub async fn stream_evidence(&self, uuids: Vec<String>) -> rusqlite::Result<HashMap<String, crate::dupes::Evidence>> {
        self.call(move |c| {
            let mut titled = c.prepare(
                "SELECT EXISTS (SELECT 1 FROM plays WHERE uuid = ?1 AND is_song = 1) OR EXISTS (SELECT 1 FROM now WHERE uuid = ?1 AND is_song = 1)",
            )?;
            let mut info = c.prepare("SELECT json FROM stream_info WHERE uuid = ?1")?;
            let mut out = HashMap::with_capacity(uuids.len());
            for u in uuids {
                let t: bool = titled.query_row([&u], |r| r.get(0))?;
                let json: Option<String> = info.query_row([&u], |r| r.get(0)).optional()?;
                let icy = json.and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok()).is_some_and(|v| v["kind"] == "icy");
                out.insert(u, crate::dupes::Evidence { titled: t, icy });
            }
            Ok(out)
        })
        .await
    }

    // ---------- admin pages ----------

    /// Everything `overrides.rs` keeps. A pinned station whose details are
    /// gone from `stations` is left out (and logged).
    pub async fn load_overrides(&self) -> rusqlite::Result<crate::overrides::Overrides> {
        self.call(|c| {
            let mut o = crate::overrides::Overrides::default();
            let mut st = c.prepare("SELECT a.uuid, a.mode, s.name, s.url FROM admin_stations a LEFT JOIN stations s USING (uuid)")?;
            let rows = st.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?, r.get::<_, Option<String>>(2)?, r.get::<_, Option<String>>(3)?)))?;
            for row in rows {
                match row? {
                    (uuid, m, _, _) if m == "exclude" => {
                        o.excluded.insert(uuid);
                    }
                    (uuid, _, Some(name), Some(url)) => {
                        o.pinned.insert(uuid.clone(), crate::scheduler::Candidate { uuid, name, url });
                    }
                    (uuid, _, _, _) => tracing::warn!("pinned station {uuid} has no details stored; pin it again"),
                }
            }
            let mut st = c.prepare("SELECT phrase FROM admin_blocklist ORDER BY phrase")?;
            o.blocklist = st.query_map([], |r| r.get(0))?.collect::<rusqlite::Result<_>>()?;
            let budget: Option<String> = c
                .query_row("SELECT value FROM admin_settings WHERE key = ?1", [crate::overrides::BUDGET_KEY], |r| r.get(0))
                .optional()?;
            o.budget = budget.and_then(|v| v.parse().ok());
            Ok(o)
        })
        .await
    }

    /// `mode`: pin, exclude, or `None` to clear.
    pub async fn set_station_mode(&self, uuid: String, mode: Option<&'static str>, now: i64) -> rusqlite::Result<()> {
        self.call(move |c| {
            match mode {
                Some(m) => c.execute(
                    "INSERT INTO admin_stations (uuid, mode, at) VALUES (?1, ?2, ?3) ON CONFLICT(uuid) DO UPDATE SET mode = excluded.mode, at = excluded.at",
                    params![uuid, m, now],
                )?,
                None => c.execute("DELETE FROM admin_stations WHERE uuid = ?1", [uuid])?,
            };
            Ok(())
        })
        .await
    }

    pub async fn set_blocklist(&self, phrase: String, add: bool, now: i64) -> rusqlite::Result<()> {
        self.call(move |c| {
            if add {
                c.execute("INSERT OR IGNORE INTO admin_blocklist (phrase, at) VALUES (?1, ?2)", params![phrase, now])?;
            } else {
                c.execute("DELETE FROM admin_blocklist WHERE phrase = ?1", [phrase])?;
            }
            Ok(())
        })
        .await
    }

    pub async fn set_setting(&self, key: &'static str, value: Option<String>) -> rusqlite::Result<()> {
        self.call(move |c| {
            match value {
                Some(v) => c.execute(
                    "INSERT INTO admin_settings (key, value) VALUES (?1, ?2) ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    params![key, v],
                )?,
                None => c.execute("DELETE FROM admin_settings WHERE key = ?1", [key])?,
            };
            Ok(())
        })
        .await
    }

    /// One row per station for the admin stations table: the latest check,
    /// 24 h uptime, what it plays, its stream kind and listeners.
    pub async fn admin_rows(&self, uuids: Vec<String>, now: i64) -> rusqlite::Result<HashMap<String, AdminRow>> {
        self.call(move |c| {
            let mut last = c.prepare("SELECT at, ok, error FROM checks WHERE uuid = ?1 ORDER BY at DESC LIMIT 1")?;
            let mut day = c.prepare("SELECT AVG(ok), COUNT(*) FROM checks WHERE uuid = ?1 AND at >= ?2")?;
            let mut now_q = c.prepare("SELECT raw, is_song, since FROM now WHERE uuid = ?1")?;
            let mut info = c.prepare("SELECT json FROM stream_info WHERE uuid = ?1")?;
            let mut lis = c.prepare("SELECT current FROM listeners WHERE uuid = ?1")?;
            let mut out = HashMap::with_capacity(uuids.len());
            for u in uuids {
                let mut row = AdminRow::default();
                if let Some((at, ok, error)) = last.query_row([&u], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()? {
                    row.last_check_at = Some(at);
                    row.last_ok = Some(ok);
                    row.last_error = error;
                }
                let (up, n): (Option<f64>, i64) = day.query_row(params![u, now - 86_400], |r| Ok((r.get(0)?, r.get(1)?)))?;
                row.uptime_24h = up.map(|v| (v * 1000.0).round() / 1000.0);
                row.checks_24h = n;
                if let Some((raw, is_song, since)) = now_q.query_row([&u], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?))).optional()? {
                    row.now_raw = raw;
                    row.now_is_song = is_song;
                    row.now_since = Some(since);
                }
                let json: Option<String> = info.query_row([&u], |r| r.get(0)).optional()?;
                row.kind = json
                    .and_then(|j| serde_json::from_str::<serde_json::Value>(&j).ok())
                    .and_then(|v| v["kind"].as_str().map(str::to_string));
                row.listeners = lis.query_row([&u], |r| r.get(0)).optional()?.flatten();
                out.insert(u, row);
            }
            Ok(out)
        })
        .await
    }
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AdminRow {
    pub last_check_at: Option<i64>,
    pub last_ok: Option<bool>,
    pub last_error: Option<String>,
    pub uptime_24h: Option<f64>,
    pub checks_24h: i64,
    pub now_raw: Option<String>,
    pub now_is_song: bool,
    pub now_since: Option<i64>,
    /// icy | no-icy | hls, from the last stream check that answered.
    pub kind: Option<String>,
    pub listeners: Option<i64>,
}

fn now_row(c: &Connection, uuid: &str) -> rusqlite::Result<Option<Now>> {
    c.query_row(
        "SELECT n.raw, n.artist, n.title, n.is_song, n.since, n.checked_at, a.album, a.art_url
         FROM now n LEFT JOIN track_art a ON a.artist = n.artist AND a.title = n.title WHERE n.uuid = ?1",
        [uuid],
        |r| {
            Ok(Now {
                raw: r.get(0)?,
                artist: r.get(1)?,
                title: r.get(2)?,
                is_song: r.get(3)?,
                since: r.get(4)?,
                checked_at: r.get(5)?,
                album: r.get(6)?,
                art_url: r.get(7)?,
            })
        },
    )
    .optional()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn rebuilds_watch_state_from_past_checks() {
        let db = Db::open(":memory:").unwrap();
        db.call(|c| {
            c.execute_batch(
                "INSERT INTO now (uuid, raw, since, checked_at) VALUES ('songs', 'A - B', 900, 1000), ('silent', NULL, 50, 1000);
                 INSERT INTO plays (uuid, started_at, raw, is_song) VALUES ('songs', 900, 'A - B', 1), ('silent', 40, 'Old - Song', 1);
                 INSERT INTO checks (uuid, at, ok) VALUES
                   ('songs', 100, 1), ('songs', 1000, 1),
                   ('silent', 10, 1), ('silent', 700, 1), ('silent', 800, 0), ('silent', 900, 0), ('silent', 1000, 0);",
            )
        })
        .await
        .unwrap();
        let s = db.watch_state(vec!["songs".into(), "silent".into(), "new".into()], 999 + 3 * 3600).await.unwrap();
        assert_eq!(s["songs"], WatchState { since: Some(900), last_title_at: Some(1000), first_check: Some(100), checks: 2, checks_3h: 1, fails: 0 });
        // No title now: the last one is its latest play.
        assert_eq!(s["silent"], WatchState { since: Some(50), last_title_at: Some(40), first_check: Some(10), checks: 5, checks_3h: 1, fails: 3 });
        assert_eq!(s["new"], WatchState::default());
    }

    #[tokio::test]
    async fn a_title_sent_too_often_is_not_a_song() {
        let db = Db::open(":memory:").unwrap();
        let repeat = Repeat { max: 3, window_s: 3600 };
        let song = |a: &str, t: &str| Some(Cleaned { artist: Some(a.into()), title: Some(t.into()), is_song: true });
        let show = || song("Morning Show", "with Anna");
        // Show, song, show, song, show: three sightings are still allowed.
        let mut at = 1000;
        for (i, raw) in ["Morning Show - with Anna", "A - B", "Morning Show - with Anna", "C - D", "Morning Show - with Anna"].iter().enumerate() {
            let cl = if i % 2 == 0 { show() } else { song("X", "Y") };
            let saved = db.save_title("s".into(), Some(raw.to_string()), cl, true, repeat, at).await.unwrap();
            assert_eq!(saved, Saved { changed: true, repeated: false }, "{raw}");
            at += 300;
        }
        db.save_title("s".into(), Some("E - F".into()), song("E", "F"), true, repeat, at).await.unwrap();
        at += 300;
        // The fourth within the hour: not a song, nor are the earlier ones.
        let saved = db.save_title("s".into(), Some("Morning Show - with Anna".into()), show(), true, repeat, at).await.unwrap();
        assert_eq!(saved, Saved { changed: true, repeated: true });
        let now = db.now("s".into()).await.unwrap().unwrap();
        assert!(!now.is_song);
        assert_eq!((now.artist, now.title.as_deref()), (None, Some("Morning Show - with Anna")), "shaped like any non-song");
        let plays = db.history("s".into(), 50, None, false).await.unwrap();
        let shows: Vec<_> = plays.iter().filter(|p| p.raw.starts_with("Morning")).collect();
        assert_eq!(shows.len(), 4);
        assert!(shows.iter().all(|p| !p.is_song && p.artist.is_none() && p.title.as_deref() == Some(p.raw.as_str())));
        assert!(plays.iter().filter(|p| !p.raw.starts_with("Morning")).all(|p| p.is_song));
        // Search follows: the show is found by its raw text, not as a song.
        let fts: i64 = db.call(|c| c.query_row("SELECT COUNT(*) FROM plays_fts WHERE plays_fts MATCH 'anna'", [], |r| r.get(0))).await.unwrap();
        assert_eq!(fts, 4);
        let by_artist: i64 = db.call(|c| c.query_row("SELECT COUNT(*) FROM plays_fts WHERE plays_fts MATCH 'artist:morning'", [], |r| r.get(0))).await.unwrap();
        assert_eq!(by_artist, 0);
        // `/json/classify` counts the same way: the title on the air now is
        // that play, another title would be one more sighting.
        assert_eq!(db.sightings("s".into(), "Morning Show - with Anna".into(), at - 3600).await.unwrap(), 4);
        assert_eq!(db.sightings("s".into(), "E - F".into(), at - 3600).await.unwrap(), 2);

        // A long song whose title keeps dropping out (empty metadata blocks)
        // is one play, not one per return.
        for i in 0..7 {
            let raw = (i % 2 == 0).then(|| "Long - Mix".to_string());
            let cl = raw.as_ref().and_then(|_| song("Long", "Mix"));
            let saved = db.save_title("f".into(), raw, cl, true, repeat, 1000 + i * 180).await.unwrap();
            assert!(!saved.repeated);
        }
        let mixes = db.history("f".into(), 50, None, true).await.unwrap();
        assert_eq!(mixes.len(), 1);
        assert!(db.now("f".into()).await.unwrap().unwrap().is_song);
        assert_eq!(db.sightings("f".into(), "Long - Mix".into(), 0).await.unwrap(), 1);

        // Spread over more than the window, the same title stays a song.
        for i in 0..5 {
            let t = 100_000 + i * 2000;
            db.save_title("o".into(), Some("Hit - Song".into()), song("Hit", "Song"), true, repeat, t).await.unwrap();
            let saved = db.save_title("o".into(), Some("G - H".into()), song("G", "H"), true, repeat, t + 1000).await.unwrap();
            assert!(!saved.repeated);
        }
        assert!(db.history("o".into(), 50, None, true).await.unwrap().iter().any(|p| p.raw == "Hit - Song"));

        // Off, or not recorded (an unmonitored station): no rule.
        for (uuid, rep, record) in [("off", Repeat::OFF, true), ("live", repeat, false)] {
            for i in 0..6 {
                let raw = if i % 2 == 0 { "Show - Name" } else { "I - J" };
                let saved = db.save_title(uuid.into(), Some(raw.into()), song("a", "b"), record, rep, 1000 + i * 60).await.unwrap();
                assert!(!saved.repeated, "{uuid}");
            }
        }
    }

    #[tokio::test]
    async fn joins_art_to_songs_by_artist_and_title() {
        let db = Db::open(":memory:").unwrap();
        db.call(|c| {
            c.execute_batch(
                "INSERT INTO stations (uuid, name, url, top_rank, fetched_at) VALUES ('t', 'Triton FM', 'http://a', 1, 0), ('i', 'Icy FM', 'http://b', 2, 0);
                 INSERT INTO now (uuid, raw, artist, title, is_song, since, checked_at) VALUES
                   ('t', 'Niran Ünsal - Haktan', 'Niran Ünsal', 'Haktan', 1, 100, 100),
                   ('i', 'NIRAN ÜNSAL - haktan', 'NIRAN ÜNSAL', 'haktan', 1, 100, 100);
                 INSERT INTO plays (uuid, started_at, raw, artist, title, is_song) VALUES
                   ('t', 100, 'Niran Ünsal - Haktan', 'Niran Ünsal', 'Haktan', 1),
                   ('t', 50, 'Other - Song', 'Other', 'Song', 1);",
            )
        })
        .await
        .unwrap();
        db.save_art("Niran Ünsal".into(), "Haktan".into(), Some("Haktan".into()), Some("https://x/a.jpg".into()), "triton", 100).await.unwrap();
        // A later update without art keeps what we had.
        db.save_art("Niran Ünsal".into(), "Haktan".into(), None, None, "triton", 200).await.unwrap();

        let n = db.now("t".into()).await.unwrap().unwrap();
        assert_eq!((n.album.as_deref(), n.art_url.as_deref()), (Some("Haktan"), Some("https://x/a.jpg")));
        let h = db.history("t".into(), 10, None, false).await.unwrap();
        assert_eq!(h.iter().map(|p| p.art_url.as_deref()).collect::<Vec<_>>(), [Some("https://x/a.jpg"), None]);
        let q = crate::search::fts_query(Some("ünsal"), None, None).unwrap();
        assert!(db.search_plays(q.clone(), None, None, true, 10).await.unwrap().iter().all(|f| f.art_url.is_some()));
        let found = db.search_now(q, 0, true, 10).await.unwrap();
        assert_eq!(found.len(), 2);
        assert!(found.iter().all(|f| f.album.as_deref() == Some("Haktan")));
        assert!(db.on_air(0).await.unwrap().iter().all(|(_, f)| f.art_url.is_some()));
        // Another station's casing matches too. NOCASE folds ASCII letters
        // only; here "Ü" is the same in both, so only ASCII letters differ.
        let n = db.now("i".into()).await.unwrap().unwrap();
        assert_eq!(n.art_url.as_deref(), Some("https://x/a.jpg"));
    }

}
