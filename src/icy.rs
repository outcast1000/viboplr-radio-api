//! One check of a stream: connect, read the headers and the first ICY metadata
//! block, disconnect. Also turns raw `StreamTitle`s into artist / title.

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
}

impl Probe {
    fn fail(err: impl Into<String>, http_status: Option<u16>, ttfb_ms: Option<u32>) -> Self {
        Probe { ok: false, http_status, ttfb_ms, error: Some(err.into()), info: None, title: None }
    }
}

pub async fn probe(client: &reqwest::Client, url: &str, timeout: Duration, max_read: usize, allow_private: bool) -> Probe {
    let parsed = match Url::parse(url) {
        Ok(u) if url_allowed(&u, allow_private) => u,
        Ok(_) => return Probe::fail("address not allowed", None, None),
        Err(_) => return Probe::fail("invalid url", None, None),
    };
    match tokio::time::timeout(timeout, probe_inner(client, parsed, max_read)).await {
        Ok(p) => p,
        Err(_) => Probe::fail("timeout", None, None),
    }
}

async fn probe_inner(client: &reqwest::Client, url: Url, max_read: usize) -> Probe {
    let is_hls = url.path().to_ascii_lowercase().ends_with(".m3u8");
    let start = Instant::now();
    let resp = match client.get(url).header("Icy-MetaData", "1").send().await {
        Ok(r) => r,
        Err(e) => return Probe::fail(short_error(&e), None, None),
    };
    let ttfb = Some(start.elapsed().as_millis().min(u32::MAX as u128) as u32);
    let status = resp.status().as_u16();
    if !resp.status().is_success() {
        return Probe::fail(format!("http {status}"), Some(status), ttfb);
    }
    let mut info = stream_info(resp.headers());
    let ctype = info.content_type.clone().unwrap_or_default().to_ascii_lowercase();
    if is_hls || ctype.contains("mpegurl") {
        info.kind = "hls".into();
        return Probe { ok: true, http_status: Some(status), ttfb_ms: ttfb, error: None, info: Some(info), title: None };
    }
    if ctype.starts_with("text/html") {
        return Probe::fail("not an audio stream", Some(status), ttfb);
    }
    let Some(metaint) = info.metaint.filter(|m| *m > 0 && (*m as usize) < max_read) else {
        info.kind = "no-icy".into();
        return Probe { ok: true, http_status: Some(status), ttfb_ms: ttfb, error: None, info: Some(info), title: None };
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
                return Probe { ok: true, http_status: Some(status), ttfb_ms: ttfb, error: None, info: Some(info), title };
            }
        }
        if buf.len() > max_read {
            return Probe::fail("metadata not found", Some(status), ttfb);
        }
        match resp.chunk().await {
            Ok(Some(c)) => buf.extend_from_slice(&c),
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

/// Splits `Artist - Title` and decides whether this is a song or something else
/// (the station's name, an ad, an id, a URL...).
pub fn clean(raw: &str, names: &[&str]) -> Cleaned {
    let raw = raw.trim();
    let lower = raw.to_lowercase();
    let not_song = |title: Option<String>| Cleaned { artist: None, title, is_song: false };

    if raw.is_empty() {
        return not_song(None);
    }
    if lower.contains("http://") || lower.contains("https://") || lower.contains("www.") && !lower.contains(" - ") {
        return not_song(Some(raw.to_string()));
    }
    if raw.chars().all(|c| !c.is_alphabetic()) {
        return not_song(Some(raw.to_string()));
    }
    if NOT_SONGS.iter().any(|w| lower == *w || lower.starts_with(&format!("{w} "))) {
        return not_song(Some(raw.to_string()));
    }
    for n in names {
        let n = n.trim().to_lowercase();
        if n.chars().count() >= 4 && (lower == n || lower.starts_with(&format!("{n} -")) || lower.contains(&n) && !lower.contains(" - ")) {
            return not_song(Some(raw.to_string()));
        }
    }
    let split = [" - ", " – ", " — ", " ~ "].iter().find_map(|sep| raw.split_once(sep));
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
}
