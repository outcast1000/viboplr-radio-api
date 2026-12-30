//! One check of a stream: connect, read the headers and the first ICY metadata
//! block, disconnect. Also turns raw `StreamTitle`s into artist / title.

use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use reqwest::header::HeaderMap;
use serde::Serialize;
use url::Url;

use crate::net::url_allowed;
use crate::stream::StreamClient;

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
    /// Bytes read: response heads (redirects included) and body, after TLS.
    /// Counted on failures and timeouts too.
    pub bytes: u64,
}

impl Probe {
    fn fail(err: impl Into<String>, http_status: Option<u16>, ttfb_ms: Option<u32>) -> Self {
        Probe { ok: false, http_status, ttfb_ms, error: Some(err.into()), info: None, title: None, bytes: 0 }
    }
}

/// `second_block`: when the first metadata block is empty, read the next one
/// too (radiojar sends empty ones at random). It costs up to one more
/// `icy-metaint` of audio, so callers ask for it only for stations that send
/// titles.
pub async fn probe(client: &StreamClient, url: &str, timeout: Duration, max_read: usize, allow_private: bool, second_block: bool) -> Probe {
    probe_with(client, url, timeout, max_read, allow_private, second_block, &mut None).await
}

/// What a probe saw, for the admin's "probe now".
#[derive(Debug, Clone, Default, Serialize)]
pub struct Trace {
    /// The URL that answered, after `hops`.
    pub url: String,
    /// Redirects followed: (URL, status).
    pub hops: Vec<(String, u16)>,
    pub headers: Vec<(String, String)>,
    /// Each ICY metadata block read, decoded (an empty one is "").
    pub meta_blocks: Vec<String>,
}

/// `probe`, also returning what it saw.
pub async fn probe_traced(client: &StreamClient, url: &str, timeout: Duration, max_read: usize, allow_private: bool, second_block: bool) -> (Probe, Trace) {
    let mut trace = Some(Trace::default());
    let p = probe_with(client, url, timeout, max_read, allow_private, second_block, &mut trace).await;
    (p, trace.unwrap_or_default())
}

async fn probe_with(client: &StreamClient, url: &str, timeout: Duration, max_read: usize, allow_private: bool, second_block: bool, trace: &mut Option<Trace>) -> Probe {
    let parsed = match Url::parse(url) {
        Ok(u) if url_allowed(&u, allow_private) => u,
        Ok(_) => return Probe::fail("address not allowed", None, None),
        Err(_) => return Probe::fail("invalid url", None, None),
    };
    let received = AtomicU64::new(0);
    // A second metadata block is only worth waiting for until just before the
    // timeout: the first one is a valid (empty) result.
    let second_by = tokio::time::Instant::now() + timeout.saturating_sub(Duration::from_millis(250));
    let mut p = match tokio::time::timeout(timeout, probe_inner(client, parsed, max_read, second_block.then_some(second_by), &received, trace)).await {
        Ok(p) => p,
        Err(_) => Probe::fail("timeout", None, None),
    };
    p.bytes = received.load(Ordering::Relaxed);
    p
}

async fn probe_inner(client: &StreamClient, url: Url, max_read: usize, second_by: Option<tokio::time::Instant>, received: &AtomicU64, trace: &mut Option<Trace>) -> Probe {
    let is_hls = url.path().to_ascii_lowercase().ends_with(".m3u8");
    let start = Instant::now();
    let mut resp = match client.get(url, received).await {
        Ok(r) => r,
        Err(e) => return Probe::fail(e.short(), None, None),
    };
    let ttfb = Some(start.elapsed().as_millis().min(u32::MAX as u128) as u32);
    let status = resp.status;
    if let Some(t) = trace.as_mut() {
        t.url.clone_from(&resp.url);
        t.hops.clone_from(&resp.hops);
        t.headers = resp.headers.iter().map(|(k, v)| (k.to_string(), decode(v.as_bytes()))).collect();
    }
    if !(200..300).contains(&status) {
        return Probe::fail(format!("http {status}"), Some(status), ttfb);
    }
    let mut info = stream_info(&resp.headers);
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

    let done = |info, title| Probe { ok: true, http_status: Some(status), ttfb_ms: ttfb, error: None, info: Some(info), title, bytes: 0 };

    // `at` is the offset of the metadata block's length byte. After an empty
    // first block, read the next one too when asked (`second_by`) and when it
    // fits in `max_read`.
    let mut buf: Vec<u8> = Vec::with_capacity(metaint + 1024);
    let mut at = metaint;
    let mut second = false;
    loop {
        if buf.len() > at {
            let len = buf[at] as usize * 16;
            if buf.len() >= at + 1 + len {
                if let Some(t) = trace.as_mut() {
                    t.meta_blocks.push(decode(&buf[at + 1..at + 1 + len]));
                }
                if len == 0 && !second && second_by.is_some() && at + 1 + metaint < max_read {
                    second = true;
                    at += 1 + metaint;
                    continue;
                }
                return done(info, parse_stream_title(&decode(&buf[at + 1..at + 1 + len])));
            }
        }
        // While waiting for the second block, the first (empty) one is a result.
        if buf.len() > max_read {
            return if second { done(info, None) } else { Probe::fail("metadata not found", Some(status), ttfb) };
        }
        let chunk = if let (true, Some(by)) = (second, second_by) {
            match tokio::time::timeout_at(by, resp.chunk(received)).await {
                Ok(c) => c,
                Err(_) => return done(info, None),
            }
        } else {
            resp.chunk(received).await
        };
        match chunk {
            Ok(Some(c)) => buf.extend_from_slice(&c),
            Ok(None) if second => return done(info, None),
            Ok(None) => return Probe::fail("stream ended", Some(status), ttfb),
            Err(_) if second => return done(info, None),
            Err(e) => return Probe::fail(e.short(), Some(status), ttfb),
        }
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

pub const NOT_SONGS: &[&str] = &["unknown", "advert", "advertisement", "commercial", "jingle", "station id", "news", "werbung", "publicité", "publicidad"];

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

/// Decodes a form-encoded title (`Ella+Henderson+-+Alibi`): `+` is a space and
/// `%XX` a byte. Only for titles that have a `+` and no whitespace, so a real
/// "C+C" in a title with spaces is left alone.
fn form_decoded(raw: &str) -> Option<String> {
    if !raw.contains('+') || raw.contains(char::is_whitespace) {
        return None;
    }
    let hex = |c: u8| (c as char).to_digit(16).map(|d| d as u8);
    let b = raw.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match (b[i], b.get(i + 1).copied().and_then(hex), b.get(i + 2).copied().and_then(hex)) {
            (b'+', ..) => out.push(b' '),
            (b'%', Some(h), Some(l)) => {
                out.push(h << 4 | l);
                i += 2;
            }
            (c, ..) => out.push(c),
        }
        i += 1;
    }
    Some(decode(&out))
}

/// "Ella Henderson, RudimentalElla Henderson, Rudimental": the same text twice
/// with nothing between (a station bug), as one copy.
fn undoubled(s: &str) -> &str {
    let half = s.len() / 2;
    if s.len().is_multiple_of(2) && half > 0 && s.is_char_boundary(half) && s[..half] == s[half..] {
        &s[..half]
    } else {
        s
    }
}

/// `ARTIST~TITLE~ALBUM~YEAR~?~DURATION~START~START~STATION` (RadioMediaset:
/// Radio 105, Virgin Radio Italy): artist and title from the first two fields.
/// Only this layout: Virgin Radio Classic Rock sends 11 fields with the title
/// first, so the order can't be told from the separators alone.
fn tilde_fields(raw: &str) -> Option<(String, String)> {
    let f: Vec<&str> = raw.split('~').collect();
    if f.len() != 9 || f[5].is_empty() || !f[5].bytes().all(|c| c.is_ascii_digit()) {
        return None;
    }
    let (a, t) = (f[0].trim(), f[1].trim());
    (!a.is_empty() && !t.is_empty()).then(|| (a.to_string(), t.to_string()))
}

/// Words before " by " that credit someone other than a performer:
/// "Hosted by DJ Mike" is not a song called "Hosted".
const CREDITS: &[&str] = &["hosted", "presented", "mixed", "powered", "brought to you", "produced", "sponsored", "selected", "curated", "programmed", "streamed", "made", "music"];

/// True when the text before a " by " credits someone other than a performer.
fn is_credit(before_by: &str) -> bool {
    let t = before_by.trim().to_lowercase();
    CREDITS.iter().any(|w| t == *w || t.ends_with(&format!(" {w}")))
}

/// "Joy to the World by Natalie Grant - Christmas Vinyl on walmradio.com": a
/// last ` - ` part of the form "… on <web address>", after a "Title by
/// Artist", is the station's promotion. Returns the "Title by Artist".
fn without_promo_tail(song: &str) -> Option<&str> {
    let (i, sep) = SEPARATORS[..3].iter().filter_map(|s| song.rfind(s).map(|i| (i, *s))).max()?;
    let (head, tail) = (song[..i].trim(), &song[i + sep.len()..]);
    let (_, address) = tail.rsplit_once(" on ")?;
    if !is_web_address(address) || has_web_address(head) || SEPARATORS.iter().any(|s| head.contains(s)) {
        return None;
    }
    let (title, artist) = head.rsplit_once(" by ")?;
    (!title.trim().is_empty() && !artist.trim().is_empty() && !is_credit(title)).then_some(head)
}

/// Lowercase, without whitespace: "Magic FM" and "MagicFM" are the same name.
fn compact(s: &str) -> String {
    s.chars().filter(|c| !c.is_whitespace()).flat_map(char::to_lowercase).collect()
}

/// "Work - Movement by Performer | WALM2 - walmradio.com" (WALM 2 HD): the
/// station's short name after a ` | `, then its web address, is promotion.
/// Returns what comes before it. The short name must be one word that starts
/// the address's host ("walm" in "walmradio") or the station's name ("WALM 2 HD").
fn without_station_tag<'a>(s: &'a str, names: &[&str]) -> Option<&'a str> {
    let (i, sep) = SEPARATORS.iter().filter_map(|x| s.rfind(x).map(|i| (i, *x))).max()?;
    let address = s[i + sep.len()..].trim();
    if !is_web_address(address) {
        return None;
    }
    let (head, tag) = s[..i].rsplit_once(" | ")?;
    let (head, tag) = (head.trim(), compact(tag));
    if head.is_empty() || tag.chars().count() < 3 || !tag.chars().all(char::is_alphanumeric) {
        return None;
    }
    let host = address.to_lowercase();
    let host = host.trim_start_matches("https://").trim_start_matches("http://").trim_start_matches("www.");
    let host: String = host.split('.').next().unwrap_or("").chars().filter(|c| c.is_alphabetic()).collect();
    let letters: String = tag.chars().filter(|c| c.is_alphabetic()).collect();
    let of_host = letters.chars().count() >= 3 && host.starts_with(&letters);
    let of_name = names.iter().any(|n| compact(n).starts_with(&tag));
    (of_host || of_name).then_some(head)
}

/// "Work - Movement by Performer": split on the last " by " when it follows the
/// last separator. Everything before it, dashes included, is the title.
fn performer_after_movement(song: &str) -> Option<(&str, &str)> {
    let tail_at = SEPARATORS[..4].iter().filter_map(|x| song.rfind(x).map(|i| i + x.len())).max().unwrap_or(0);
    let j = tail_at + song[tail_at..].rfind(" by ")?;
    let (title, artist) = (&song[..j], &song[j + " by ".len()..]);
    let last_part = &song[tail_at..j];
    (!last_part.trim().is_empty() && !artist.trim().is_empty() && !is_credit(last_part)).then_some((artist, title))
}

/// Byte length of the start of `s` that is `name`, whitespace and case ignored,
/// ending at a word boundary: "MagicFM Live!" starts with "Magic FM".
fn name_prefix_len(s: &str, name: &str) -> Option<usize> {
    let mut want = compact(name).chars().collect::<Vec<_>>().into_iter().peekable();
    want.peek()?;
    let mut end = 0;
    for (i, c) in s.char_indices() {
        if want.peek().is_none() {
            break;
        }
        if c.is_whitespace() {
            continue;
        }
        for lc in c.to_lowercase() {
            if want.next() != Some(lc) {
                return None;
            }
        }
        end = i + c.len_utf8();
    }
    if want.peek().is_some() {
        return None;
    }
    (!s[end..].chars().next().is_some_and(char::is_alphanumeric)).then_some(end)
}

/// Words that make a name sound like a station's.
const STATION_WORDS: &[&str] = &["radio", "rádio", "radyo", "fm"];

/// True when the first part is the station, not an artist: its name
/// ("MagicFM", for "Magic FM"), its name and more ("MagicFM Live!", only for
/// names of two or more words) or the start of its name ("Virgin Radio", for
/// "Virgin Radio Italy", only when that start has two or more words and sounds
/// like a station, so "Kumar Sanu" on "Kumar Sanu Radio" is still an artist).
/// Whatever follows is not taken as a song, even an "X - Y": it is as often a
/// show ("SKYROCK - Difool - Le Morning") or a layout in another order
/// ("MY RADIO DJ - Title - Film - Singers") as an "Artist - Title".
fn starts_with_station(song: &str, names: &[&str]) -> bool {
    let Some(i) = SEPARATORS[..4].iter().filter_map(|x| song.find(x)).min() else { return false };
    let first = song[..i].trim();
    let words = |s: &str| s.split_whitespace().count();
    names.iter().any(|n| {
        let n = n.trim();
        if compact(n).chars().count() < 4 {
            return false;
        }
        match name_prefix_len(first, n) {
            Some(len) if len == first.len() => return true,
            Some(_) if words(n) >= 2 => return true,
            _ => {}
        }
        let lf = first.to_lowercase();
        words(first) >= 2 && compact(first).len() < compact(n).len() && STATION_WORDS.iter().any(|w| contains_words(&lf, w)) && name_prefix_len(n, first).is_some()
    })
}

/// "Eska ROCK: Artist - Title": the station's name as a label, removed.
fn without_label<'a>(s: &'a str, names: &[&str]) -> &'a str {
    let mut s = s;
    for n in names {
        let n = n.trim();
        if n.chars().count() >= 4 && s.len() > n.len() + 1 && s.is_char_boundary(n.len()) && s[..n.len()].eq_ignore_ascii_case(n) && s[n.len()..].starts_with(':') {
            s = s[n.len() + 1..].trim();
        }
    }
    s
}

/// Splits `Artist - Title` and decides whether this is a song or something else
/// (the station's name, an ad, an id, a URL...). `names` are the station's
/// name and its `icy-name`. (The service uses `classify`.)
#[cfg(test)]
pub fn clean(raw: &str, names: &[&str]) -> Cleaned {
    classify(raw, names, &[]).0
}

/// Splits `Artist - Title` and decides whether this is a song, saying why:
/// "song", or why it is not one. `names` are the station's name and its
/// `icy-name`. `extra`: more phrases that are never songs (lowercase), set
/// on the admin pages; a title that contains one as whole words is rejected.
pub fn classify(raw: &str, names: &[&str], extra: &[String]) -> (Cleaned, &'static str) {
    let raw = raw.trim();
    let not_song = |title: Option<String>, why: &'static str| (Cleaned { artist: None, title, is_song: false }, why);

    if raw.is_empty() {
        return not_song(None, "empty");
    }
    // Other layouts some stations send, turned into the usual one. `raw` is
    // kept as received.
    let decoded = form_decoded(raw);
    // Each field gets the cleanup a whole title gets: web addresses, label.
    let fields = tilde_fields(raw).map(|(a, t)| (without_label(&strip_web_addresses(&a), names).to_string(), strip_web_addresses(&t)));
    let text = match (&fields, &decoded) {
        (Some((a, t)), _) => format!("{a} - {t}"),
        (None, Some(d)) => d.clone(),
        (None, None) => raw.to_string(),
    };
    // Web addresses around a song are decoration; a title that still mentions
    // one is the station talking about itself, unless it only follows a song.
    // WALM 2's "… by Performer | WALM2 - walmradio.com": the performer is after a " by ".
    let (text, tagged) = match fields.is_none().then(|| without_station_tag(&text, names)).flatten() {
        Some(head) => (head.to_string(), true),
        None => (text, false),
    };
    let mut song = strip_web_addresses(&text);
    let mut title_by_artist = false;
    if has_web_address(&song) {
        match without_promo_tail(&song) {
            Some(head) if fields.is_none() => {
                title_by_artist = true;
                song = head.to_string();
            }
            _ => return not_song(Some(raw.to_string()), "web address"),
        }
    }
    if song.is_empty() || fields.as_ref().is_some_and(|(a, t)| a.is_empty() || t.is_empty() || has_web_address(a) || has_web_address(t)) {
        return not_song(Some(raw.to_string()), "empty field");
    }
    let song = without_label(&song, names);
    // "MagicFM - Publicitate", "Virgin Radio - Style Rock": the station first.
    if starts_with_station(song, names) {
        return not_song(Some(raw.to_string()), "station name");
    }
    let lower = song.to_lowercase();
    if song.chars().all(|c| !c.is_alphabetic()) {
        return not_song(Some(raw.to_string()), "no letters");
    }
    if NOT_SONGS.iter().any(|w| lower == *w || lower.starts_with(&format!("{w} "))) {
        return not_song(Some(raw.to_string()), "blocklist");
    }
    if extra.iter().any(|p| contains_words(&lower, p)) {
        return not_song(Some(raw.to_string()), "custom blocklist");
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
            return not_song(Some(raw.to_string()), "station name");
        }
    }
    let split = match &fields {
        Some((a, t)) => Some((a.as_str(), t.as_str())),
        None if title_by_artist => song.rsplit_once(" by ").map(|(t, a)| (a, t)),
        None if tagged => performer_after_movement(song).or_else(|| SEPARATORS[..4].iter().find_map(|sep| song.split_once(sep))),
        None => SEPARATORS[..4].iter().find_map(|sep| song.split_once(sep)),
    };
    let Some((a, t)) = split else {
        return not_song(Some(raw.to_string()), "no artist - title");
    };
    let (mut a, t) = (a.trim(), t.trim());
    if decoded.is_some() {
        a = undoubled(a);
    }
    if a.is_empty() || t.is_empty() || a.eq_ignore_ascii_case(t) || a.chars().all(|c| !c.is_alphabetic()) && t.chars().all(|c| !c.is_alphabetic()) {
        return not_song(Some(raw.to_string()), "bad artist or title");
    }
    for n in names {
        let n = compact(n);
        if n.chars().count() >= 4 && compact(a) == n {
            return not_song(Some(raw.to_string()), "artist is the station");
        }
    }
    (Cleaned { artist: Some(a.to_string()), title: Some(t.to_string()), is_song: true }, "song")
}

/// Why an accepted song may not be one, for the admin's title review.
pub fn doubt(c: &Cleaned) -> Option<&'static str> {
    let (Some(a), Some(t)) = (&c.artist, &c.title) else { return None };
    let (la, lt) = (a.to_lowercase(), t.to_lowercase());
    if a.chars().count() > 60 || t.chars().count() > 100 {
        Some("very long")
    } else if SEPARATORS[..4].iter().any(|s| t.contains(s)) {
        Some("title has another separator")
    } else if ["radio", "fm", "on air", "live"].iter().any(|w| contains_words(&la, w)) {
        Some("artist sounds like a station")
    } else if a.starts_with('@') || a.contains('#') || t.contains('#') {
        Some("social handle or hashtag")
    } else if la.chars().filter(|c| c.is_ascii_digit()).count() * 2 > la.chars().count() || lt.chars().filter(|c| c.is_ascii_digit()).count() * 2 > lt.chars().count() {
        Some("mostly digits")
    } else {
        None
    }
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
    fn classify_says_why() {
        let why = |raw: &str| classify(raw, &["Radio Armisa"], &[]).1;
        assert_eq!(why("Daft Punk - One More Time"), "song");
        assert_eq!(why(""), "empty");
        assert_eq!(why("Listen on www.example.com"), "web address");
        assert_eq!(why("12345"), "no letters");
        assert_eq!(why("Advertisement"), "blocklist");
        assert_eq!(why("Radio Armisa live"), "station name");
        assert_eq!(why("Just a sentence"), "no artist - title");
        // The admin's phrases, as whole words.
        let extra = vec!["promo break".to_string()];
        assert_eq!(classify("Promo Break - Summer", &[], &extra).1, "custom blocklist");
        assert_eq!(classify("Promo Breaker - Summer", &[], &extra).1, "song");
    }

    #[test]
    fn doubts_odd_songs() {
        let d = |raw: &str| doubt(&clean(raw, &[]));
        assert_eq!(d("Daft Punk - One More Time"), None);
        assert_eq!(d("Radio Hits FM - Morning Show"), Some("artist sounds like a station"));
        assert_eq!(d("Artist - Title - Remix"), Some("title has another separator"));
        assert_eq!(d("@djsomeone - New Track"), Some("social handle or hashtag"));
        assert_eq!(d("Not a song"), None, "only songs are doubted");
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
        not_song("Tony DJ - Ascolta su radioarmisa.com", &[]);
        not_song("walmradio.com", &[]);
        not_song("Listen on myradio.fm/app", &[]);
        not_song("Best hits - radio.co.uk", &[]);
        not_song("Tracklist: https://dancewave.online/", &[]);
        not_song("radiovanya.ru", &[]);
        not_song("Mix by audio-joiner.com", &[]);
        // Credits, not songs (code review).
        not_song("Hosted by DJ Mike - Listen on myradio.net", &[]);
        not_song("The Morning Show presented by Anna - Live on myradio.fm", &[]);
        not_song("Powered by Icecast - mystation.fm", &[]);
        // The promotion must read "… on <web address>".
        not_song("Song of India by Enoch Light - visit walmradio.com today", &[]);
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

    #[test]
    fn title_by_artist_before_a_promotion() {
        // Seen on radio.viboplr.com, 2026-12-24 (issue #6).
        let names = ["Christmas Vinyl HD", ""];
        assert_eq!(song("Joy to the World by Natalie Grant - Christmas Vinyl on walmradio.com", &names), ("Natalie Grant".into(), "Joy to the World".into()));
        assert_eq!(song("The First Noel by Percy Faith - Christmas Vinyl on walmradio.com", &names), ("Percy Faith".into(), "The First Noel".into()));
        let names = ["Classic Vinyl HD", ""];
        assert_eq!(song("Song of India by Enoch Light & The Light Brigade - Classic Vinyl on walmradio.com", &names), ("Enoch Light & The Light Brigade".into(), "Song of India".into()));
        assert_eq!(song("Auf Wiedersehen, My Dear by Mitch Miller & The Gang - Classic Vinyl on walmradio.com", &names), ("Mitch Miller & The Gang".into(), "Auf Wiedersehen, My Dear".into()));
        // The last " by " separates the artist.
        assert_eq!(song("Stand by Me by Ben E. King - Classic Vinyl on walmradio.com", &names), ("Ben E. King".into(), "Stand by Me".into()));
        // Only after a "Title by Artist": seen on radio.viboplr.com, 2026-12-25.
        not_song("Addliss - FRISKY | In Between - Addliss | FRISKY.fm for track titles and to stream this mix", &["Frisky", ""]);
        not_song("Faith Hill - Breathe - Listen on myradio.net", &[]);
        // Without the promotion, " by " is part of the title, not a separator.
        not_song("Stand by Me", &[]);
        not_song("Mix by audio-joiner.com", &[]);
        not_song("Best hits by radio.co.uk - Listen on radio.co.uk", &[]);
    }

    #[test]
    fn performer_after_the_movement() {
        // Seen on radio.viboplr.com, 2026-12-25 (issue #9): WALM 2 HD.
        let names = ["WALM 2 HD", ""];
        assert_eq!(
            song("Fountains of Rome - IV. Villa Medici Fountain at Sunset (Remastered 2021) by Fritz Reiner | WALM2 - walmradio.com", &names),
            ("Fritz Reiner".into(), "Fountains of Rome - IV. Villa Medici Fountain at Sunset (Remastered 2021)".into())
        );
        assert_eq!(
            song("My Lord, What A Mornin' - Dir. Dr. Kenneth T. Kosche by Concordia University Kammerchor | WALM2 - walmradio.com", &names),
            ("Concordia University Kammerchor".into(), "My Lord, What A Mornin' - Dir. Dr. Kenneth T. Kosche".into())
        );
        assert_eq!(
            song("Symphony Nº 1 in C Minor Op. 68 - Un Poco Sostenuto - Allegro - Meno Allegro by Maurice Abravanel | WALM2 - walmradio.com", &names),
            ("Maurice Abravanel".into(), "Symphony Nº 1 in C Minor Op. 68 - Un Poco Sostenuto - Allegro - Meno Allegro".into())
        );
        assert_eq!(
            song("The Firebird : Stravinsky: The Firebird - Infernal Dance of all Kashchei's Subject's by Shlomo Mintz | WALM2 - walmradio.com", &names),
            ("Shlomo Mintz".into(), "The Firebird : Stravinsky: The Firebird - Infernal Dance of all Kashchei's Subject's".into())
        );
        assert_eq!(song("The Prodigal by Mormon Tabernacle Choir | WALM2 - walmradio.com", &names), ("Mormon Tabernacle Choir".into(), "The Prodigal".into()));
        // The short name is told by the address alone too.
        assert_eq!(song("The Prodigal by Mormon Tabernacle Choir | WALM2 - walmradio.com", &[]).0, "Mormon Tabernacle Choir");
        // Without the station's tag, " by " is part of the title.
        assert_eq!(song("The Beatles - Stand by Me | myradio.net", &[]), ("The Beatles".into(), "Stand by Me".into()));
        // A word that is neither the address's host nor the station's name is kept.
        assert_eq!(song("Daft Punk - Aerodynamic | Discovery - radio.fm", &[]), ("Daft Punk".into(), "Aerodynamic | Discovery".into()));
        // With it, a performer is still needed, and a credit isn't one.
        assert_eq!(song("Stand by Me by Ben E. King | WALM2 - walmradio.com", &names), ("Ben E. King".into(), "Stand by Me".into()));
        not_song("Hosted by DJ Mike | WALM2 - walmradio.com", &names);
    }

    #[test]
    fn station_name_first_is_not_a_song() {
        // Seen on radio.viboplr.com, 2026-12-28 (issue #12): Magic FM. The
        // name is written without its space, and the songs after it are not
        // taken: the same shape is a show or another layout elsewhere.
        let names = ["Magic FM", ""];
        not_song("MagicFM - Tina Turner - GoldenEye", &names);
        not_song("MagicFM  Live! - Always the best music", &names);
        not_song("MagicFM - Publicitate", &names);
        not_song("MagicFM Live! - Stiri", &names);
        not_song("Magic FM", &names);
        // Seen on radio.viboplr.com, 2026-12-30.
        not_song("SKYROCK - Difool - Le Morning", &["Skyrock", ""]);
        not_song("MY RADIO DJ - Maharaja - Govinda", &["MY RADIO DJ", ""]);
        not_song("RADIOROSAK FM - Jangan Menilai Dari Segi Rupa", &["Radio Rosak", ""]);
        // Whole words: "MagicFMX" is another name.
        assert_eq!(song("MagicFMX - Publicitate", &names).0, "MagicFMX");
        // A one-word name followed by more words is an artist ("Radio" / "Radio Head").
        assert_eq!(song("Radio Head - Creep", &["Radio", ""]).0, "Radio Head");
    }

    #[test]
    fn start_of_the_station_name_is_the_station() {
        // Seen on radio.viboplr.com, 2026-12-25 (issue #10): Virgin Radio Italy's slogan.
        let names = ["Virgin Radio Italy", ""];
        not_song("Virgin Radio - Style Rock", &names);
        // An artist the station is named after is still an artist.
        assert_eq!(song("Kumar Sanu - Tujhe Dekha To", &["Kumar Sanu Radio", ""]).0, "Kumar Sanu");
        assert_eq!(song("The Beatles - Help!", &["The Beatles Radio", ""]).0, "The Beatles");
        // One word isn't enough to be the station.
        assert_eq!(song("Virgin - Ain't No Sunshine", &names).0, "Virgin");
    }

    #[test]
    fn tilde_separated_fields() {
        // Seen on radio.viboplr.com, 2026-12-24 (issue #6). Left in capitals as sent.
        let raw = "GAZZELLE~OGNI VOLTA CHE SEI QUI~~2026~~186~2026-12-24T01:39:43~2026-12-24T01:39:43~Radio 105";
        assert_eq!(song(raw, &["Radio 105 Network", ""]), ("GAZZELLE".into(), "OGNI VOLTA CHE SEI QUI".into()));
        let raw = "WHO~PINBALL WIZARD~TOMMY~1969~~174~2026-12-24T01:40:18~2026-12-24T01:40:18~Virgin Radio";
        assert_eq!(song(raw, &["Virgin Radio Italy", ""]), ("WHO".into(), "PINBALL WIZARD".into()));
        // Empty fields, too few fields, the station as the artist.
        not_song("~~~2026~~186~2026-12-24T01:39:43~2026-12-24T01:39:43~Radio 105", &[]);
        not_song("A~B~C", &[]);
        // Seen on radio.viboplr.com, 2026-12-25: another layout, title first. Left alone.
        not_song("Watching The Wheels~John Lennon~~1981~~206~2026-12-25T21:08:36~2026-12-25T21:10:09~Virgin Radio Classic Rock~93.25~74542f54-d562-4ab3-bbe9-5fc57fab3c40", &["Virgin Radio Classic Rock", ""]);
        not_song("~OASIS (KNEBWORTH 1996) PT.3~SPECIALE~0~~2443~2026-12-25T22:03:58~2026-12-25T22:03:58~Virgin Radio", &["Virgin Radio Italy", ""]);
        not_song("RADIO 105~SPOT~~~~30~2026-12-24T01:39:43~2026-12-24T01:39:43~Radio 105", &["Radio 105", ""]);
        // Fields are cleaned like titles (code review).
        let raw = "WHO~PINBALL WIZARD (www.radio105.net)~TOMMY~1969~~174~2026-12-24T01:40:18~2026-12-24T01:40:18~Virgin Radio";
        assert_eq!(song(raw, &[]), ("WHO".into(), "PINBALL WIZARD".into()));
        let raw = "Radio 105: GAZZELLE~OGNI VOLTA CHE SEI QUI~~2026~~186~2026-12-24T01:39:43~2026-12-24T01:39:43~Radio 105";
        assert_eq!(song(raw, &["Radio 105", ""]), ("GAZZELLE".into(), "OGNI VOLTA CHE SEI QUI".into()));
        not_song("www.radio105.net~SPOT~~~~30~2026-12-24T01:39:43~2026-12-24T01:39:43~Radio 105", &[]);
        // " ~ " with spaces is still a plain separator.
        assert_eq!(song("Faith Hill ~ Breathe", &[]), ("Faith Hill".into(), "Breathe".into()));
    }

    #[test]
    fn form_encoded_titles() {
        // Seen on radio.viboplr.com, 2026-12-24 (issue #6): the artist is sent twice.
        let raw = "Ella+Henderson,+RudimentalElla+Henderson,+Rudimental+-+Alibi+(feat.+Rudimental)";
        assert_eq!(song(raw, &[]), ("Ella Henderson, Rudimental".into(), "Alibi (feat. Rudimental)".into()));
        assert_eq!(song("Sigur+R%C3%B3s+-+Hopp%C3%ADpolla", &[]), ("Sigur Rós".into(), "Hoppípolla".into()));
        // A "+" in a title with spaces is a real "+".
        assert_eq!(song("C+C Music Factory - Gonna Make You Sweat", &[]).0, "C+C Music Factory");
        not_song("Top+40+Hits", &[]);
        assert_eq!(clean(raw, &[]).title.as_deref(), Some("Alibi (feat. Rudimental)"));
    }

    #[test]
    fn undoubles_only_exact_repeats() {
        assert_eq!(undoubled("ABBAABBA"), "ABBA");
        assert_eq!(undoubled("ABBA"), "ABBA");
        assert_eq!(undoubled("Duran Duran"), "Duran Duran");
        assert_eq!(undoubled(""), "");
    }
}
