//! Turns search parameters into an FTS5 query.
//!
//! Input is split into words the same way the `unicode61` tokenizer does
//! (letters and digits), so no FTS5 syntax from a client ever reaches SQLite.
//! Every word must occur; the last word of each field may be the start of a
//! word ("propa" finds "Propane"). Case and accents are ignored by the index.

/// At most this many words per field, and this many characters per word.
const MAX_WORDS: usize = 8;
const MAX_WORD_CHARS: usize = 40;

fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .take(MAX_WORDS)
        .map(|w| w.chars().take(MAX_WORD_CHARS).collect())
        .collect()
}

/// `columns : ("w1" "w2"*)`, or `None` when the text has no words.
fn group(columns: &str, text: Option<&str>) -> Option<String> {
    let ws = words(text?);
    let last = ws.len().checked_sub(1)?;
    let terms: Vec<String> = ws
        .iter()
        .enumerate()
        // A one-character prefix would match nearly everything.
        .map(|(i, w)| if i == last && w.chars().count() >= 2 { format!("\"{w}\"*") } else { format!("\"{w}\"") })
        .collect();
    Some(format!("{columns} : ({})", terms.join(" ")))
}

/// The FTS5 query for `artist`, `title` and `q` (either column), all of which
/// must match. `None` when there is nothing to search for, or less than two
/// letters or digits in total.
pub fn fts_query(artist: Option<&str>, title: Option<&str>, q: Option<&str>) -> Option<String> {
    let chars: usize = [artist, title, q].iter().flatten().flat_map(|s| words(s)).map(|w| w.chars().count()).sum();
    if chars < 2 {
        return None;
    }
    let groups: Vec<String> = [group("artist", artist), group("title", title), group("{artist title}", q)].into_iter().flatten().collect();
    (!groups.is_empty()).then(|| groups.join(" AND "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;

    #[test]
    fn builds_queries() {
        assert_eq!(fts_query(Some("Daft Punk"), None, None).as_deref(), Some(r#"artist : ("Daft" "Punk"*)"#));
        assert_eq!(
            fts_query(Some("abba"), Some("waterloo"), Some("x")).as_deref(),
            Some(r#"artist : ("abba"*) AND title : ("waterloo"*) AND {artist title} : ("x")"#)
        );
        // FTS5 syntax is never passed through.
        assert_eq!(fts_query(None, None, Some(r#"a" OR title:* NEAR("#)).as_deref(), Some(r#"{artist title} : ("a" "OR" "title" "NEAR"*)"#));
        assert_eq!(fts_query(None, None, Some("Beyoncé")).as_deref(), Some(r#"{artist title} : ("Beyoncé"*)"#));
        // Too little to search for.
        assert_eq!(fts_query(None, None, None), None);
        assert_eq!(fts_query(Some("a"), None, Some("  ")), None);
        assert_eq!(fts_query(None, None, Some("!!! ---")), None);
    }

    fn db() -> Db {
        Db::open(":memory:").unwrap()
    }

    async fn sql(db: &Db, s: &'static str) {
        db.call(move |c| c.execute_batch(s)).await.unwrap();
    }

    const DATA: &str = "
        INSERT INTO stations (uuid, name, url, fetched_at) VALUES ('s1', 'One FM', 'http://a', 0), ('s2', 'Two FM', 'http://b', 0);
        INSERT INTO plays (uuid, started_at, raw, artist, title, is_song) VALUES
            ('s1', 100, 'Beyoncé - Halo', 'Beyoncé', 'Halo', 1),
            ('s2', 200, 'Pendulum - Propane Nightmares', 'Pendulum', 'Propane Nightmares', 1),
            ('s1', 300, 'Beyonce - Crazy in Love', 'Beyonce', 'Crazy in Love', 1),
            ('s2', 400, 'Halo FM jingle', NULL, 'Halo FM jingle', 0);
        INSERT INTO now (uuid, raw, artist, title, is_song, since, checked_at) VALUES
            ('s1', 'Daft Punk - One More Time', 'Daft Punk', 'One More Time', 1, 1000, 1100),
            ('s2', 'Daft Punk - Around the World', 'Daft Punk', 'Around the World', 1, 1050, 1050);
    ";

    async fn plays(db: &Db, artist: Option<&str>, title: Option<&str>, q: Option<&str>, songs_only: bool) -> Vec<(String, i64)> {
        let query = fts_query(artist, title, q).unwrap();
        db.search_plays(query, None, None, songs_only, 50).await.unwrap().into_iter().map(|f| (f.uuid, f.at)).collect()
    }

    #[tokio::test]
    async fn searches_history() {
        let db = db();
        sql(&db, DATA).await;
        // Case and accents ignored; newest first; station attached.
        assert_eq!(plays(&db, Some("BEYONCE"), None, None, true).await, [("s1".into(), 300), ("s1".into(), 100)]);
        let r = db.search_plays(fts_query(Some("beyoncé"), None, None).unwrap(), None, None, true, 50).await.unwrap();
        assert_eq!(r[0].name.as_deref(), Some("One FM"));
        // Prefix on the last word only.
        assert_eq!(plays(&db, None, Some("propa"), None, true).await, [("s2".into(), 200)]);
        assert_eq!(plays(&db, None, Some("propane night"), None, true).await.len(), 1);
        assert_eq!(plays(&db, None, Some("nightmares propane"), None, true).await.len(), 1);
        assert!(plays(&db, None, Some("propa nightmares"), None, true).await.is_empty());
        // Fields are separate; q covers both.
        assert!(plays(&db, Some("halo"), None, None, true).await.is_empty());
        assert_eq!(plays(&db, None, None, Some("halo"), true).await, [("s1".into(), 100)]);
        // Non-songs only when asked.
        assert_eq!(plays(&db, None, None, Some("halo"), false).await, [("s2".into(), 400), ("s1".into(), 100)]);
        // Time bounds.
        let q = fts_query(Some("beyonce"), None, None).unwrap();
        assert_eq!(db.search_plays(q.clone(), Some(300), None, true, 50).await.unwrap().len(), 1);
        assert_eq!(db.search_plays(q.clone(), None, Some(300), true, 50).await.unwrap().len(), 1);
        assert_eq!(db.search_plays(q, None, None, true, 1).await.unwrap().len(), 1);
        // Pruned plays leave the index.
        db.prune(0, 7, 250).await.unwrap();
        assert_eq!(plays(&db, Some("beyonce"), None, None, true).await, [("s1".into(), 300)]);
    }

    #[tokio::test]
    async fn searches_now_playing() {
        let db = db();
        sql(&db, DATA).await;
        let now = |db: &Db, title: &'static str, seen_since: i64| {
            let db = db.clone();
            async move { db.search_now(fts_query(None, Some(title), None).unwrap(), seen_since, true, 50).await.unwrap().into_iter().map(|f| f.uuid).collect::<Vec<_>>() }
        };
        assert_eq!(now(&db, "one more", 0).await, ["s1"]);
        // Most recently started first; stale rows left out.
        let all = db.search_now(fts_query(Some("daft punk"), None, None).unwrap(), 0, true, 50).await.unwrap();
        assert_eq!(all.iter().map(|f| f.uuid.as_str()).collect::<Vec<_>>(), ["s2", "s1"]);
        assert_eq!(db.search_now(fts_query(Some("daft punk"), None, None).unwrap(), 1060, true, 50).await.unwrap().len(), 1);
        // A new title replaces the old one in the index.
        sql(&db, "INSERT INTO now (uuid, raw, artist, title, is_song, since, checked_at) VALUES ('s1', 'Abba - Waterloo', 'Abba', 'Waterloo', 1, 1200, 1200)
                  ON CONFLICT(uuid) DO UPDATE SET raw = excluded.raw, artist = excluded.artist, title = excluded.title,
                    is_song = excluded.is_song, since = excluded.since, checked_at = excluded.checked_at").await;
        assert!(now(&db, "one more", 0).await.is_empty());
        assert_eq!(now(&db, "waterloo", 0).await, ["s1"]);
        // Only checked_at changing keeps the entry.
        sql(&db, "UPDATE now SET checked_at = 1300 WHERE uuid = 's1'").await;
        assert_eq!(now(&db, "waterloo", 1250).await, ["s1"]);
    }

    #[tokio::test]
    async fn finds_stations_by_what_they_play() {
        let db = db();
        sql(&db, DATA).await;
        sql(&db, "INSERT INTO stations (uuid, name, url, fetched_at) VALUES ('s3', 'Three FM', 'http://c', 0);
                  INSERT INTO plays (uuid, started_at, raw, artist, title, is_song) VALUES
                    ('s2', 500, 'Daft Punk - Da Funk', 'Daft Punk', 'Da Funk', 1),
                    ('s3', 600, 'Daft Punk - Digital Love', 'Daft Punk', 'Digital Love', 1),
                    ('s3', 700, 'Daft Punk - Aerodynamic', 'Daft Punk', 'Aerodynamic', 1);
                  UPDATE now SET checked_at = 1100 WHERE uuid = 's2';
                  INSERT INTO now (uuid, raw, artist, title, is_song, since, checked_at) VALUES
                    ('s3', 'Abba - SOS', 'Abba', 'SOS', 1, 1080, 1100)").await;
        let q = || fts_query(Some("daft punk"), None, None).unwrap();
        let (r, capped) = db.search_stations(q(), 1000, true, 5000, 50).await.unwrap();
        assert!(!capped);
        // On air first (newest song first), then by latest play.
        assert_eq!(r.iter().map(|m| m.uuid.as_str()).collect::<Vec<_>>(), ["s2", "s1", "s3"]);
        assert!(r[0].on_air && r[1].on_air && !r[2].on_air);
        // An on-air station keeps its history count.
        assert_eq!((r[0].plays, r[0].last.as_ref().map(|f| f.at)), (1, Some(500)));
        assert_eq!((r[1].plays, r[1].last.is_none()), (0, true));
        // A history-only station: its count, latest match, and what it plays now.
        assert_eq!(r[2].plays, 2);
        assert_eq!(r[2].last.as_ref().and_then(|f| f.title.as_deref()), Some("Aerodynamic"));
        assert_eq!(r[2].now.as_ref().and_then(|f| f.title.as_deref()), Some("SOS"));
        assert_eq!(r[2].name.as_deref(), Some("Three FM"));
        // A stale now is neither "on air" nor shown as now.
        let (r, _) = db.search_stations(q(), 1101, true, 5000, 50).await.unwrap();
        assert_eq!(r.iter().map(|m| (m.uuid.as_str(), m.on_air, m.now.is_some())).collect::<Vec<_>>(), [("s3", false, false), ("s2", false, false)]);
        // The history cap is reported; the limit cuts stations, not counts.
        let (r, capped) = db.search_stations(q(), 1000, true, 1, 50).await.unwrap();
        assert!(capped);
        assert_eq!(r.iter().map(|m| m.plays).sum::<u32>(), 1);
        assert_eq!(db.search_stations(q(), 1000, true, 5000, 1).await.unwrap().0.len(), 1);
    }

    #[tokio::test]
    async fn lists_what_monitored_stations_play() {
        let db = db();
        sql(&db, DATA).await;
        sql(&db, "UPDATE stations SET top_rank = 1, favicon = 'http://a/logo.png' WHERE uuid = 's1';
                  UPDATE stations SET top_rank = 2 WHERE uuid = 's2';
                  INSERT INTO stations (uuid, name, url, fetched_at) VALUES ('s3', 'Asked FM', 'http://c', 0);
                  INSERT INTO now (uuid, raw, artist, title, is_song, since, checked_at) VALUES
                    ('s3', 'Abba - SOS', 'Abba', 'SOS', 1, 1090, 1090)").await;
        let uuids = |r: Vec<(crate::db::Station, crate::db::Found)>| r.into_iter().map(|(s, _)| s.uuid).collect::<Vec<_>>();
        // Monitored only, newest song first, with the station.
        let all = db.on_air(0).await.unwrap();
        assert_eq!(all[1].0.favicon.as_deref(), Some("http://a/logo.png"));
        assert_eq!(all[1].1.title.as_deref(), Some("One More Time"));
        assert_eq!(uuids(all), ["s2", "s1"]);
        // Stale checks and non-songs left out.
        assert_eq!(uuids(db.on_air(1060).await.unwrap()), ["s1"]);
        sql(&db, "UPDATE now SET is_song = 0 WHERE uuid = 's1'").await;
        assert_eq!(uuids(db.on_air(1060).await.unwrap()), Vec::<String>::new());
    }

    #[tokio::test]
    async fn indexes_an_existing_database() {
        let path = std::env::temp_dir().join(format!("radio-search-test-{}.sqlite", fastrand::u64(..)));
        {
            // The v0.1 schema, without search.
            let c = rusqlite::Connection::open(&path).unwrap();
            c.execute_batch(
                "CREATE TABLE plays (id INTEGER PRIMARY KEY, uuid TEXT NOT NULL, started_at INTEGER NOT NULL, raw TEXT NOT NULL, artist TEXT, title TEXT, is_song INTEGER NOT NULL);
                 CREATE TABLE now (uuid TEXT PRIMARY KEY, raw TEXT, artist TEXT, title TEXT, is_song INTEGER NOT NULL DEFAULT 0, since INTEGER NOT NULL, checked_at INTEGER NOT NULL);
                 INSERT INTO plays (uuid, started_at, raw, artist, title, is_song) VALUES ('s1', 1, 'Abba - Waterloo', 'Abba', 'Waterloo', 1);
                 INSERT INTO now (uuid, raw, artist, title, is_song, since, checked_at) VALUES ('s1', 'Abba - SOS', 'Abba', 'SOS', 1, 1, 1);",
            )
            .unwrap();
        }
        for _ in 0..2 {
            // Opening twice must not index the rows twice.
            let db = Db::open(path.to_str().unwrap()).unwrap();
            assert_eq!(db.search_plays(fts_query(Some("abba"), None, None).unwrap(), None, None, true, 50).await.unwrap().len(), 1);
            assert_eq!(db.search_now(fts_query(None, Some("sos"), None).unwrap(), 0, true, 50).await.unwrap().len(), 1);
        }
        for ext in ["", "-wal", "-shm"] {
            let _ = std::fs::remove_file(format!("{}{ext}", path.display()));
        }
    }
}
