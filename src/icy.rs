//! One check of a stream: connect, read the headers and the first ICY metadata
//! block, disconnect. Also turns raw `StreamTitle`s into artist / title.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use serde::Serialize;
use url::Url;

use crate::net::url_allowed;

#[derive(Debug, Clone, Default, Serialize)]
pub struct StreamInfo {
    pub kind: String, // icy | no-icy | hls
    pub icy_name: Option<String>,
    pub icy_genre: Option<String>,
    pub icy_description: Option<String>,
    pub icy_url: Option<String>,
    pub icy_br: Option<String>,
    pub icy_sr: Option<String>,
    pub content_type: Option<String>,
    pub server: Option<String>,
    pub metaint: Option<u32>,
}

#[derive(Debug, Clone)]
pub struct Probe {
    pub ok: bool,
    pub http_status: Option<u16>,
    pub ttfb_ms: Option<u32>,
    pub error: Option<String>,
    pub info: Option<StreamInfo>,
    /// Raw `StreamTitle`, `None` when the stream sends none or it is empty.
    pub title: Option<String>,
    /// Bytes received: response headers and body, without TLS overhead.
    /// Counted on failures and timeouts too.
    pub bytes: u64,
}

impl Probe {
    fn fail(err: impl Into<String>, http_status: Option<u16>, ttfb_ms: Option<u32>) -> Self {
        Probe { ok: false, http_status, ttfb_ms, error: Some(err.into()), info: None, title: None, bytes: 0 }
    }
}

pub async fn probe(client: &reqwest::Client, url: &str, timeout: Duration, max_read: usize, allow_private: bool) -> Probe {
    let parsed = match Url::parse(url) {
        Ok(u) if url_allowed(&u, allow_private) => u,
        Ok(_) => return Probe::fail("address not allowed", None, None),
        Err(_) => return Probe::fail("invalid url", None, None),
    };
    let received = AtomicU64::new(0);
    let mut p = match tokio::time::timeout(timeout, probe_inner(client, parsed, max_read, &received)).await {
        Ok(p) => p,
        Err(_) => Probe::fail("timeout", None, None),
    };
    p.bytes = received.load(Ordering::Relaxed);
    p
}

async fn probe_inner(client: &reqwest::Client, url: Url, max_read: usize, received: &AtomicU64) -> Probe {
    let is_hls = url.path().to_ascii_lowercase().ends_with(".m3u8");
    let start = Instant::now();
    let resp = match client.get(url).header("Icy-MetaData", "1").send().await {
        Ok(r) => r,
        Err(e) => return Probe::fail(short_error(&e), None, None),
    };
    let ttfb = Some(start.elapsed().as_millis().min(u32::MAX as u128) as u32);
    // Status line and headers, roughly as sent.
    let head = 20 + resp.headers().iter().map(|(k, v)| k.as_str().len() + v.len() + 4).sum::<usize>();
    received.fetch_add(head as u64, Ordering::Relaxed);
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        return Probe::fail(format!("http {status}"), Some(status), ttfb);
    }
    let mut info = stream_info(resp.headers());
    let ctype = info.content_type.clone().unwrap_or_default().to_ascii_lowercase();
    if is_hls || ctype.contains("mpegurl") {
        info.kind = "hls".into();
        return Probe { ok: true, http_status: Some(status), ttfb_ms: ttfb, error: None, info: Some(info), title: None, bytes: 0 };
    }
    if ctype.starts_with("text/html") {
        return Probe::fail("not an audio stream", Some(status), ttfb);
    }
    let Some(metaint) = info.metaint.filter(|m| *m > 0 && (*m as usize) < max_read) else {
        info.kind = "no-icy".into();
        return Probe { ok: true, http_status: Some(status), ttfb_ms: ttfb, error: None, info: Some(info), title: None, bytes: 0 };
    };
    info.kind = "icy".into();
    let metaint = metaint as usize;

    let mut resp = resp;
    let mut buf: Vec<u8> = Vec::with_capacity(metaint + 1024);
    loop {
        if buf.len() > metaint {
            let len = buf[metaint] as usize * 16;
            if buf.len() >= metaint + 1 + len {
                let title = parse_stream_title(&decode(&buf[metaint + 1..metaint + 1 + len]));
                return Probe { ok: true, http_status: Some(status), ttfb_ms: ttfb, error: None, info: Some(info), title, bytes: 0 };
            }
        }
        if buf.len() > max_read {
            return Probe::fail("metadata not found", Some(status), ttfb);
        }
        match resp.chunk().await {
            Ok(Some(c)) => {
                received.fetch_add(c.len() as u64, Ordering::Relaxed);
                buf.extend_from_slice(&c);
            }
            Ok(None) => return Probe::fail("stream ended", Some(status), ttfb),
            Err(e) => return Probe::fail(short_error(&e), Some(status), ttfb),
        }
    }
}

fn short_error(e: &reqwest::Error) -> String {
    if e.is_timeout() {
        "timeout".into()
    } else if e.is_connect() {
        "connect failed".into()
    } else if e.is_redirect() {
        "redirect refused".into()
    } else {
        // reqwest errors can be long chains; keep the top line.
        e.to_string().chars().take(120).collect()
    }
}

fn header(h: &HeaderMap, name: &str) -> Option<String> {
    let v = h.get(name)?;
    let s = decode(v.as_bytes()).trim().to_string();
    (!s.is_empty()).then(|| s.chars().take(300).collect())
}

fn stream_info(h: &HeaderMap) -> StreamInfo {
    StreamInfo {
        kind: String::new(),
        icy_name: header(h, "icy-name"),
        icy_genre: header(h, "icy-genre"),
        icy_description: header(h, "icy-description"),
        icy_url: header(h, "icy-url"),
        icy_br: header(h, "icy-br"),
        icy_sr: header(h, "icy-sr"),
        content_type: header(h, "content-type"),
        server: header(h, "server"),
        metaint: header(h, "icy-metaint").and_then(|v| v.parse().ok()),
    }
}

/// UTF-8 when valid, otherwise Latin-1 (what most old encoders send).
pub fn decode(b: &[u8]) -> String {
    let b = match b.iter().rposition(|&c| c != 0) {
        Some(i) => &b[..=i],
        None => return String::new(),
    };
    match std::str::from_utf8(b) {
        Ok(s) => s.to_string(),
        Err(_) => b.iter().map(|&c| c as char).collect(),
    }
}

pub fn parse_stream_title(meta: &str) -> Option<String> {
    let start = meta.find("StreamTitle='")? + "StreamTitle='".len();
    let rest = &meta[start..];
    let end = rest.find("';").unwrap_or_else(|| rest.trim_end_matches('\'').len());
    let t = rest[..end].trim();
    (!t.is_empty()).then(|| t.chars().take(300).collect())
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Cleaned {
    pub artist: Option<String>,
    pub title: Option<String>,
    pub is_song: bool,
}

const NOT_SONGS: &[&str] = &["unknown", "advert", "advertisement", "commercial", "jingle", "station id", "news", "werbung", "publicité", "publicidad"];

/// Top-level domains that mark a word as a web address (`walmradio.com`).
/// A short list on purpose: a dot between letters also occurs in song titles
/// ("St.Elmo's Fire").
const TLDS: &[&str] = &[
    "com", "net", "org", "info", "biz", "fm", "am", "radio", "online", "live", "music", "stream", "tv", "io", "me",
    "eu", "uk", "de", "fr", "it", "es", "nl", "be", "at", "ch", "pl", "gr", "ru", "pt", "se", "no", "dk", "fi",
    "cz", "hu", "ro", "us", "ca", "au", "br", "ar", "mx",
];

/// True when `needle` occurs in `hay` as whole words (not inside a longer word).
fn contains_words(hay: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    hay.match_indices(needle).any(|(i, _)| {
        let before = hay[..i].chars().next_back();
        let after = hay[i + needle.len()..].chars().next();
        !before.is_some_and(char::is_alphanumeric) && !after.is_some_and(char::is_alphanumeric)
    })
}

/// True when `s` contains a URL or a bare domain such as `walmradio.com`.
fn has_web_address(s: &str) -> bool {
    let lower = s.to_lowercase();
    if lower.contains("http://") || lower.contains("https://") || lower.contains("www.") {
        return true;
    }
    lower.split(|c: char| c.is_whitespace() || "()[]{}<>|,;:!?\"'".contains(c)).any(|word| {
        let word = word.trim_end_matches(['.', '/']);
        let Some((host, tld)) = word.rsplit_once('.') else { return false };
        let host = host.rsplit('.').next().unwrap_or(host);
        host.chars().count() >= 2
            && host.chars().all(|c| c.is_alphanumeric() || c == '-')
            && TLDS.contains(&tld.split('/').next().unwrap_or(tld))
    })
}

/// True when `s` is nothing but a web address: `walmradio.com`, `(www.radio.fm)`.
fn is_web_address(s: &str) -> bool {
    let s = s.trim();
    !s.is_empty() && !s.contains(char::is_whitespace) && has_web_address(s)
}

const SEPARATORS: [&str; 5] = [" - ", " – ", " — ", " ~ ", " | "];

/// Removes the web addresses a station adds around a song: a `(…)` or `[…]`
/// group that contains one, and a ` - ` / ` | ` part that is only one.
/// "Sm3na.com - Umm Kulthum - Sertul7b (www.sm3na.com)" becomes
/// "Umm Kulthum - Sertul7b". A sentence that mentions one
/// ("Classic Vinyl on walmradio.com") is left alone.
fn strip_web_addresses(raw: &str) -> String {
    // Bracketed groups.
    let mut out = String::with_capacity(raw.len());
    let mut rest = raw;
    while let Some(open) = rest.find(['(', '[']) {
        let close = if rest[open..].starts_with('(') { ')' } else { ']' };
        let Some(len) = rest[open..].find(close) else { break };
        let group = &rest[open + 1..open + len];
        out.push_str(&rest[..open]);
        if !has_web_address(group) {
            out.push_str(&rest[open..=open + len]);
        }
        rest = &rest[open + len + 1..];
    }
    out.push_str(rest);

    // Parts between separators.
    let mut parts: Vec<(&str, &str)> = Vec::new();
    let (mut sep, mut rest) = ("", out.as_str());
    loop {
        match SEPARATORS.iter().filter_map(|s| rest.find(s).map(|i| (i, *s))).min() {
            Some((i, next)) => {
                parts.push((sep, &rest[..i]));
                sep = next;
                rest = &rest[i + next.len()..];
            }
            None => {
                parts.push((sep, rest));
                break;
            }
        }
    }
    let kept: Vec<_> = parts.into_iter().filter(|(_, p)| !is_web_address(p)).collect();
    let mut s = String::new();
    for (i, (sep, p)) in kept.iter().enumerate() {
        if i > 0 {
            s.push_str(sep);
        }
        s.push_str(p.trim());
    }
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Splits `Artist - Title` and decides whether this is a song or something else
/// (the station's name, an ad, an id, a URL...). `names` are the station's
/// name and its `icy-name`.
pub fn clean(raw: &str, names: &[&str]) -> Cleaned {
    let raw = raw.trim();
    let not_song = |title: Option<String>| Cleaned { artist: None, title, is_song: false };

    if raw.is_empty() {
        return not_song(None);
    }
    // Web addresses around a song are decoration; a title that still mentions
    // one is the station talking about itself.
    let mut song = strip_web_addresses(raw);
    if song.is_empty() || has_web_address(&song) {
        return not_song(Some(raw.to_string()));
    }
    // "Eska ROCK: Artist - Title": the station's name as a label.
    for n in names {
        let n = n.trim();
        if n.chars().count() >= 4 && song.len() > n.len() + 1 && song.is_char_boundary(n.len()) && song[..n.len()].eq_ignore_ascii_case(n) && song[n.len()..].starts_with(':') {
            song = song[n.len() + 1..].trim().to_string();
        }
    }
    let song = song.as_str();
    let lower = song.to_lowercase();
    if song.chars().all(|c| !c.is_alphabetic()) {
        return not_song(Some(raw.to_string()));
    }
    if NOT_SONGS.iter().any(|w| lower == *w || lower.starts_with(&format!("{w} "))) {
        return not_song(Some(raw.to_string()));
    }
    for n in names {
        let n = n.trim().to_lowercase();
        if n.chars().count() < 4 {
            continue;
        }
        // A name of two or more words ("Radio Armisa") is specific enough to
        // reject any title that contains it. A one-word name ("Sunshine") may
        // be part of a real song, so only reject the title when it is the name,
        // starts with it, or is a plain message that mentions it.
        let multi_word = n.split_whitespace().count() >= 2;
        if lower == n || lower.starts_with(&format!("{n} -")) || multi_word && contains_words(&lower, &n) || contains_words(&lower, &n) && !lower.contains(" - ") {
            return not_song(Some(raw.to_string()));
        }
    }
    let split = SEPARATORS[..4].iter().find_map(|sep| song.split_once(sep));
    let Some((a, t)) = split else {
        return not_song(Some(raw.to_string()));
    };
    let (a, t) = (a.trim(), t.trim());
    if a.is_empty() || t.is_empty() || a.eq_ignore_ascii_case(t) || a.chars().all(|c| !c.is_alphabetic()) && t.chars().all(|c| !c.is_alphabetic()) {
        return not_song(Some(raw.to_string()));
    }
    for n in names {
        let n = n.trim().to_lowercase();
        if n.chars().count() >= 4 && a.to_lowercase() == n {
            return not_song(Some(raw.to_string()));
        }
    }
    Cleaned { artist: Some(a.to_string()), title: Some(t.to_string()), is_song: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stream_title() {
        assert_eq!(parse_stream_title("StreamTitle='Daft Punk - One More Time';StreamUrl='';").as_deref(), Some("Daft Punk - One More Time"));
        assert_eq!(parse_stream_title("StreamTitle='Guns N' Roses - Don't Cry';").as_deref(), Some("Guns N' Roses - Don't Cry"));
        assert_eq!(parse_stream_title("StreamTitle='';"), None);
        assert_eq!(parse_stream_title("nothing"), None);
    }

    #[test]
    fn decodes_latin1() {
        assert_eq!(decode(b"Caf\xe9\0\0"), "Café");
        assert_eq!(decode("Café".as_bytes()), "Café");
    }

    #[test]
    fn cleans_titles() {
        let names = ["Europe 1", "Radio Paradise"];
        let c = clean("Joe McBride - Walking In Rhythm", &names);
        assert!(c.is_song);
        assert_eq!(c.artist.as_deref(), Some("Joe McBride"));
        assert_eq!(c.title.as_deref(), Some("Walking In Rhythm"));

        assert!(!clean("Europe 1 - La radio libre", &names).is_song);
        assert!(!clean("711736 - 711736", &names).is_song);
        assert!(!clean("BBC World Service Online", &names).is_song);
        assert!(!clean("https://example.com", &names).is_song);
        assert!(!clean("Advert - Buy now", &names).is_song);
        assert!(!clean("", &names).is_song);
        assert!(clean("Pendulum – Propane Nightmares", &names).is_song);
    }

    fn song(raw: &str, names: &[&str]) -> (String, String) {
        let c = clean(raw, names);
        assert!(c.is_song, "{raw:?} should be a song");
        (c.artist.unwrap(), c.title.unwrap())
    }

    fn not_song(raw: &str, names: &[&str]) {
        let c = clean(raw, names);
        assert!(!c.is_song, "{raw:?} should not be a song, got {:?} / {:?}", c.artist, c.title);
        assert_eq!(c.title.as_deref(), Some(raw.trim()), "a non-song keeps its raw text");
    }

    #[test]
    fn station_name_anywhere_is_not_a_song() {
        // Seen on radio.viboplr.com, 2026-12-24 (issue #1).
        not_song("Tony DJ - Sei sintonizzato su Radio Armisa!", &["Radio Armisa", "Radio Armisa"]);
        not_song("Radio Armisa - Intro", &["Radio Armisa", ""]);
        not_song("You are listening to RADIO ARMISA", &["Radio Armisa", ""]);
        not_song("Jingle - Europe 1", &["Europe 1", ""]);
    }

    #[test]
    fn web_addresses_are_not_songs() {
        // Seen on radio.viboplr.com, 2026-12-24 (issue #1).
        not_song("Song of India by Enoch Light & The Light Brigade - Classic Vinyl on walmradio.com", &["Classic Vinyl HD", ""]);
        not_song("walmradio.com", &[]);
        not_song("Listen on myradio.fm/app", &[]);
        not_song("Best hits - radio.co.uk", &[]);
        not_song("Tracklist: https://dancewave.online/", &[]);
        not_song("radiovanya.ru", &[]);
        not_song("Mix by audio-joiner.com", &[]);
        not_song("www.example.org", &[]);
    }

    #[test]
    fn appended_web_address_keeps_the_song() {
        assert_eq!(song("Faith Hill - Breathe (www.radio.com)", &[]), ("Faith Hill".into(), "Breathe".into()));
        assert_eq!(song("Faith Hill - Breathe [radio.fm]", &[]), ("Faith Hill".into(), "Breathe".into()));
        assert_eq!(song("Faith Hill - Breathe | myradio.net", &[]), ("Faith Hill".into(), "Breathe".into()));
        assert_eq!(song("Faith Hill - Breathe - https://myradio.net", &[]), ("Faith Hill".into(), "Breathe".into()));
        // Seen on radio.viboplr.com, 2026-12-24: songs with the site's name in them.
        assert_eq!(song("Alka Yagnik - Gaanalive.com - Der Se Hua (Female Version) - Gaanalive.com", &[]), ("Alka Yagnik".into(), "Der Se Hua (Female Version)".into()));
        assert_eq!(song("Sm3na.com - Umm Kulthum -  Sertul7b", &[]), ("Umm Kulthum".into(), "Sertul7b".into()));
        assert_eq!(song("Varoius (PaglaSongs.Com) - Holi Dance 2023 NonStop(PaglaSongs)", &[]), ("Varoius".into(), "Holi Dance 2023 NonStop(PaglaSongs)".into()));
    }

    #[test]
    fn station_name_as_a_label_is_removed() {
        let (a, t) = song("Eska ROCK: Męskie Granie Orkiestra 2016 ft. Organek & Dawid Podsiadło - Wataha", &["ESKA ROCK", ""]);
        assert_eq!(a, "Męskie Granie Orkiestra 2016 ft. Organek & Dawid Podsiadło");
        assert_eq!(t, "Wataha");
    }

    #[test]
    fn real_songs_still_pass() {
        // One-word station names that are also words in real songs.
        assert_eq!(song("KC & The Sunshine Band - Get Down Tonight", &["Sunshine", ""]).0, "KC & The Sunshine Band");
        song("Madonna - Holiday", &["Holiday", ""]);
        // Whole words only: "Radio Armisa" is not inside "Radio Armisanto".
        song("Radio Armisanto - Tutti Frutti", &["Radio Armisa", ""]);
        // Dots that are not web addresses.
        song("John Parr - St.Elmo's Fire (Man in Motion)", &[]);
        song("Dr. Dre - Still D.R.E.", &[]);
        assert_eq!(song("-M- - Je dis aime", &[]).0, "-M-");
        song("M.I.A. - Paper Planes", &[]);
        song("Robbie Williams - Mr.Bojangles", &[]);
        song("Faith Hill - Where Are You Christmas [Request #173]", &["Christmas Hits Radio NL", ""]);
        song("Moloko, Boris Dlugosch, Michael Lange - Sing It Back (Boris Musical Mix) (Edit)", &["Radio Armisa", ""]);
    }
}
