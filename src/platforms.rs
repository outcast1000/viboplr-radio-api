//! Now playing from stream platforms' own metadata endpoints, without reading
//! any audio. Measured on Radio Browser's top 1,000 on 2026-12-25
//! (`tools/platforms.mjs`, docs/DESIGN.md §4.6):
//!
//! - Zeno.fm (89 stations): an event stream per mount; its first event is the
//!   current title, ~130 B. Agreed with the ICY title 80 times out of 80.
//! - Triton / StreamTheWorld (60): the latest track per mount, with its start
//!   and duration, so the next check can wait for the song to end.
//!
//! Both are fixed hosts, so a station's URL only chooses a mount name, which
//! is restricted to safe characters. The client follows no redirects.

use std::time::Duration;

use url::Url;

use crate::config::Config;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Source {
    /// Read `StreamTitle` from the stream itself (`icy.rs`).
    Icy,
    Zeno(String),
    Triton(String),
}

impl Source {
    pub fn name(&self) -> &'static str {
        match self {
            Source::Icy => "icy",
            Source::Zeno(_) => "zeno",
            Source::Triton(_) => "triton",
        }
    }
}

/// What a platform says is playing.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Meta {
    /// "Artist - Title" (or what the platform sends), `None` when nothing.
    pub raw: Option<String>,
    /// When the current song ends, if the platform knows.
    pub ends_at: Option<i64>,
    /// The mount that answered, when it differs from the one asked for.
    pub mount: Option<String>,
    pub album: Option<String>,
    /// Cover art: an http(s) URL as the platform gives it, never fetched.
    pub art_url: Option<String>,
}

fn safe_mount(s: &str) -> Option<String> {
    let ok = !s.is_empty() && s.len() <= 100 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-');
    ok.then(|| s.to_string())
}

/// Which source to read a station's titles from, by its stream URL.
pub fn detect(stream_url: &str) -> Source {
    let Ok(u) = Url::parse(stream_url) else { return Source::Icy };
    let host = u.host_str().unwrap_or_default().to_ascii_lowercase();
    let last = u.path_segments().and_then(|mut s| s.rfind(|x| !x.is_empty())).unwrap_or_default();
    if (host == "zeno.fm" || host.ends_with(".zeno.fm"))
        && let Some(m) = safe_mount(last)
    {
        return Source::Zeno(m);
    }
    if host.ends_with(".streamtheworld.com") {
        let base = last.rsplit_once('.').map_or(last, |(b, ext)| if matches!(ext.to_ascii_lowercase().as_str(), "mp3" | "aac" | "m3u8" | "pls") { b } else { last });
        let base = base.strip_suffix("_SC").unwrap_or(base);
        if let Some(m) = safe_mount(base) {
            return Source::Triton(m);
        }
    }
    Source::Icy
}

pub fn client(cfg: &Config) -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(&cfg.user_agent)
        .connect_timeout(Duration::from_secs(5))
        .timeout(cfg.check_timeout)
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("platform client")
}

/// Largest response we read; the real ones are well under 1 KB (Zeno's
/// first event) and 2 KB (one Triton track).
const MAX_BODY: usize = 32 * 1024;

/// Reads a body up to `MAX_BODY`, or until `done` says it has enough.
async fn read(mut r: reqwest::Response, bytes: &mut u64, done: impl Fn(&[u8]) -> bool) -> Result<Vec<u8>, String> {
    if !r.status().is_success() {
        return Err(format!("http {}", r.status().as_u16()));
    }
    let mut buf = Vec::new();
    while buf.len() < MAX_BODY {
        match r.chunk().await {
            Ok(Some(c)) => {
                *bytes += c.len() as u64;
                buf.extend_from_slice(&c);
                if done(&buf) {
                    break;
                }
            }
            Ok(None) => break,
            Err(e) => return Err(if e.is_timeout() { "timeout".into() } else { "read failed".into() }),
        }
    }
    Ok(buf)
}

/// Asks the platform what a station plays. `bytes` receives the body size.
pub async fn fetch(client: &reqwest::Client, src: &Source, now: i64, bytes: &mut u64) -> Result<Meta, String> {
    match src {
        Source::Icy => Err("not a platform source".into()),
        Source::Zeno(mount) => {
            let r = client
                .get(format!("https://api.zeno.fm/mounts/metadata/subscribe/{mount}"))
                .header("accept", "text/event-stream")
                .send()
                .await
                .map_err(|e| if e.is_timeout() { "timeout".to_string() } else { "connect failed".to_string() })?;
            let body = read(r, bytes, |b| zeno_event(b).is_some()).await?;
            zeno_event(&body).ok_or_else(|| "no event".into())
        }
        Source::Triton(mount) => {
            // Mounts in Radio Browser often carry an "AAC" suffix that the
            // metadata service doesn't know.
            let mut tries = vec![mount.clone()];
            if let Some(base) = mount.strip_suffix("AAC").filter(|b| !b.is_empty()) {
                tries.push(base.to_string());
            }
            let mut last = String::from("no track");
            for (i, m) in tries.iter().enumerate() {
                let url = format!("https://np.tritondigital.com/public/nowplaying?mountName={m}&numberToFetch=1&eventType=track");
                let r = match client.get(url).send().await {
                    Ok(r) => r,
                    Err(e) => return Err(if e.is_timeout() { "timeout".into() } else { "connect failed".into() }),
                };
                match read(r, bytes, |_| false).await.map(|b| triton_track(&String::from_utf8_lossy(&b), now)) {
                    Ok(Some(mut meta)) => {
                        if i > 0 {
                            meta.mount = Some(m.clone());
                        }
                        return Ok(meta);
                    }
                    Ok(None) => last = "no track".into(),
                    Err(e) => last = e,
                }
            }
            Err(last)
        }
    }
}

/// The first `data:` event of a Zeno event stream.
fn zeno_event(body: &[u8]) -> Option<Meta> {
    let text = String::from_utf8_lossy(body);
    // Only a complete line counts: the event may arrive in pieces.
    let line = text.lines().zip(text.split_inclusive('\n')).find(|(l, full)| l.starts_with("data:") && full.ends_with('\n'))?.0;
    let v: serde_json::Value = serde_json::from_str(line["data:".len()..].trim()).ok()?;
    let title = v.get("streamTitle")?.as_str()?.trim();
    Some(Meta { raw: (!title.is_empty()).then(|| title.chars().take(300).collect()), ..Meta::default() })
}

/// A song that ended this long ago is no longer "now": an ad break, news or
/// talk is on, which Triton doesn't report as tracks.
const TRITON_STALE_S: i64 = 120;

/// The latest track in a Triton now playing response.
fn triton_track(xml: &str, now: i64) -> Option<Meta> {
    let start = xml.find("<nowplaying-info ")?;
    let end = xml[start..].find("</nowplaying-info>").map_or(xml.len(), |e| start + e);
    let item = &xml[start..end];
    let prop = |name: &str| -> Option<String> {
        let open = format!("<property name=\"{name}\"><![CDATA[");
        let i = item.find(&open)? + open.len();
        let j = item[i..].find("]]>")? + i;
        let v = xml_unescape(item[i..j].trim());
        (!v.is_empty()).then_some(v)
    };
    let started = prop("cue_time_start").and_then(|v| v.parse::<i64>().ok()).map(|ms| ms / 1000).or_else(|| {
        let i = item.find("timestamp=\"")? + "timestamp=\"".len();
        item[i..].split('"').next()?.parse().ok()
    });
    let duration = prop("cue_time_duration").and_then(|v| v.parse::<i64>().ok()).map(|ms| ms / 1000).filter(|d| *d > 0);
    let ends_at = started.zip(duration).map(|(s, d)| s + d);
    if ends_at.is_some_and(|e| now - e > TRITON_STALE_S) {
        return Some(Meta::default());
    }
    let raw = match (prop("track_artist_name"), prop("cue_title")) {
        (Some(a), Some(t)) => Some(format!("{a} - {t}")),
        (a, t) => a.or(t),
    };
    let art_url = prop("track_cover_url").filter(|u| u.len() <= 500 && Url::parse(u).is_ok_and(|u| matches!(u.scheme(), "http" | "https")));
    Some(Meta {
        raw: raw.map(|r| r.chars().take(300).collect()),
        ends_at,
        mount: None,
        // Programme segments carry IDs and timestamps here ("1798156800000").
        album: prop("track_album_name").filter(|a| a.chars().any(char::is_alphabetic)).map(|a| a.chars().take(300).collect()),
        art_url,
    })
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&quot;", "\"").replace("&apos;", "'").replace("&amp;", "&")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_platforms_by_url() {
        assert_eq!(detect("https://stream.zeno.fm/ooaqxeogpfdvv"), Source::Zeno("ooaqxeogpfdvv".into()));
        assert_eq!(detect("https://stream-176.zeno.fm/0r0xa792kwzuv?zs=abc"), Source::Zeno("0r0xa792kwzuv".into()));
        assert_eq!(detect("https://playerservices.streamtheworld.com/api/livestream-redirect/JOY_TURKAAC.aac"), Source::Triton("JOY_TURKAAC".into()));
        assert_eq!(detect("http://26183.live.streamtheworld.com/LOS40_MEXICO_SC"), Source::Triton("LOS40_MEXICO".into()));
        assert_eq!(detect("https://playerservices.streamtheworld.com/api/livestream-redirect/RADIO538.mp3"), Source::Triton("RADIO538".into()));
        assert_eq!(detect("http://icecast.omroep.nl/3fm-sb-aac"), Source::Icy);
        // Lookalike hosts, odd mounts.
        assert_eq!(detect("https://zeno.fm.evil.example/abc"), Source::Icy);
        assert_eq!(detect("https://notstreamtheworld.com/X.mp3"), Source::Icy);
        assert_eq!(detect("https://stream.zeno.fm/a%2F..%2Fb"), Source::Icy);
        assert_eq!(detect("not a url"), Source::Icy);
    }

    #[test]
    fn parses_zeno_events() {
        let body = b"id:1798155402869\nevent:message\ndata:{\"mount\":\"ooaq\",\"streamTitle\":\"Haktan - Niran \xc3\x9cnsal\"}\n\n";
        assert_eq!(zeno_event(body).unwrap().raw.as_deref(), Some("Haktan - Niran Ünsal"));
        assert_eq!(zeno_event(b"data:{\"streamTitle\":\"\"}\n").unwrap().raw, None);
        // Incomplete: wait for the rest of the line.
        assert_eq!(zeno_event(b"id:1\ndata:{\"streamTitle\":\"Hal"), None);
        assert_eq!(zeno_event(b"retry:1000\n"), None);
    }

    const TRITON: &str = r#"<?xml version="1.0" encoding="UTF-8"?><nowplaying-info-list><nowplaying-info mountName="JOY_TURK" timestamp="1798155376" type="track"><property name="cue_time_duration"><![CDATA[347000]]></property><property name="cue_time_start"><![CDATA[1798155376000]]></property><property name="cue_title"><![CDATA[Haktan ]]></property><property name="track_album_name"><![CDATA[Haktan]]></property><property name="track_artist_name"><![CDATA[Niran Ünsal &amp; Co]]></property><property name="track_cover_url"><![CDATA[https://mediacdns.karnaval.com/media/album_media/224/albumcover_400x400/album_media_224_01.jpg?v=180413072600]]></property><property name="track_id"><![CDATA[184611]]></property></nowplaying-info></nowplaying-info-list>"#;

    #[test]
    fn parses_triton_tracks() {
        let m = triton_track(TRITON, 1_798_155_400).unwrap();
        assert_eq!(m.raw.as_deref(), Some("Niran Ünsal & Co - Haktan"));
        assert_eq!(m.ends_at, Some(1_798_155_376 + 347));
        assert_eq!(m.album.as_deref(), Some("Haktan"));
        assert_eq!(m.art_url.as_deref(), Some("https://mediacdns.karnaval.com/media/album_media/224/albumcover_400x400/album_media_224_01.jpg?v=180413072600"));
        let segment = TRITON.replace("<![CDATA[Haktan]]></property><property name=\"track_artist", "<![CDATA[1798156800000]]></property><property name=\"track_artist");
        assert_eq!(triton_track(&segment, 1_798_155_400).unwrap().album, None, "no letters: not an album");
        // Only web URLs.
        let bad = TRITON.replace("https://mediacdns.karnaval.com", "javascript:alert(1)//");
        assert_eq!(triton_track(&bad, 1_798_155_400).unwrap().art_url, None);
        // Long over: nothing is "now".
        assert_eq!(triton_track(TRITON, 1_798_155_376 + 347 + 600).unwrap(), Meta::default());
        assert_eq!(triton_track("<nowplaying-info-list></nowplaying-info-list>", 0), None);
    }
}
