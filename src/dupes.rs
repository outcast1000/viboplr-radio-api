//! Radio Browser lists some streams several times, under different names and
//! slightly different URLs (KEXP with and without a listener id, one
//! Shoutcast server as `/`, `/;` and `/stream.nsv`). Monitoring each would
//! spend the check budget on the same audio, so candidates are grouped by
//! `stream_key`: one of each group is checked (`pick`), and the others are
//! answered from its data (`AppState::stream_of`).

use std::collections::{HashMap, HashSet};

use url::Url;

use crate::scheduler::Candidate;

/// Paths a Shoutcast server answers with its one (default) stream.
const SHOUTCAST_DEFAULT: &[&str] = &["", ";", "stream", ";stream", "stream.nsv", ";stream.nsv", ";stream.mp3"];

/// What identifies a stream: host and port (the scheme and default ports
/// ignored), the path without trailing `/` or `;` (Shoutcast's aliases for
/// the default stream counting as one), and the query only when it carries
/// another URL (a proxy), since otherwise it holds tracking ids and cache
/// busters. `None` for a URL that doesn't parse.
pub fn stream_key(url: &str) -> Option<String> {
    let u = Url::parse(url.trim()).ok()?;
    let host = u.host_str()?.trim_end_matches('.').to_ascii_lowercase();
    let port = u.port().map(|p| format!(":{p}")).unwrap_or_default();
    let mut path = u.path().trim_matches('/').trim_end_matches([';', '/']).to_string();
    if SHOUTCAST_DEFAULT.contains(&path.as_str()) {
        path.clear();
    }
    // `?url=https://...` is a station; `?type=http` is not.
    let carries_url = u.query_pairs().any(|(_, v)| v.contains("://"));
    let query = if carries_url {
        let mut q: Vec<(String, String)> = u.query_pairs().map(|(k, v)| (k.into_owned(), v.into_owned())).collect();
        q.sort();
        format!("?{}", q.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("&"))
    } else {
        String::new()
    };
    Some(format!("{host}{port}/{path}{query}"))
}

/// What the database knows of a candidate's stream, to pick the one to check.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Evidence {
    /// It has sent a song title.
    pub titled: bool,
    /// Its last answer had ICY metadata.
    pub icy: bool,
}

/// Groups of candidates with the same stream: their uuids, in rank order.
/// Only groups of two or more.
pub fn groups(cands: &[Candidate]) -> Vec<Vec<String>> {
    let mut by_key: HashMap<String, Vec<String>> = HashMap::new();
    let mut order = Vec::new();
    for c in cands {
        let Some(k) = stream_key(&c.url) else { continue };
        let g = by_key.entry(k.clone()).or_default();
        if g.is_empty() {
            order.push(k);
        }
        g.push(c.uuid.clone());
    }
    order.into_iter().filter_map(|k| by_key.remove(&k)).filter(|g| g.len() > 1).collect()
}

/// For each group, the one to check: one that has sent titles, then one with
/// ICY metadata, then one monitored now (so the choice doesn't flip), then
/// the best ranked. Returns duplicate uuid -> the one checked.
pub fn pick(groups: &[Vec<String>], evidence: &HashMap<String, Evidence>, watched: &HashSet<String>) -> HashMap<String, String> {
    let mut same = HashMap::new();
    for g in groups {
        let score = |(i, u): &(usize, &String)| {
            let e = evidence.get(*u).copied().unwrap_or_default();
            (e.titled, e.icy, watched.contains(*u), std::cmp::Reverse(*i))
        };
        let Some((_, keep)) = g.iter().enumerate().max_by_key(score) else { continue };
        for u in g {
            if u != keep {
                same.insert(u.clone(), keep.clone());
            }
        }
    }
    same
}

/// The candidates to monitor, in rank order: each duplicate is replaced by
/// the one checked for its group, which so takes the group's best rank.
/// Returns (rank, candidate), each stream once.
pub fn effective<'a>(cands: &'a [Candidate], same: &HashMap<String, String>) -> Vec<(usize, &'a Candidate)> {
    let by_uuid: HashMap<&str, &Candidate> = cands.iter().map(|c| (c.uuid.as_str(), c)).collect();
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(cands.len());
    for (i, c) in cands.iter().enumerate() {
        let target = same.get(&c.uuid).and_then(|u| by_uuid.get(u.as_str()).copied()).unwrap_or(c);
        if seen.insert(target.uuid.as_str()) {
            out.push((i + 1, target));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(u: &str) -> String {
        stream_key(u).unwrap()
    }

    #[test]
    fn same_stream_same_key() {
        // Seen in Radio Browser's top 1000 (2026-12-28).
        let damar = key("https://live.radyositesihazir.com:10997/;");
        assert_eq!(key("https://live.radyositesihazir.com:10997/stream?type=http&nocache=99881"), damar);
        assert_eq!(key("https://live.radyositesihazir.com:10997/stream.nsv"), damar);
        assert_eq!(key("https://kexp.streamguys1.com/kexp160.aac?listenerid=f4bc&awparams=companionAds%3Atrue"), key("https://kexp.streamguys1.com/kexp160.aac"));
        assert_eq!(key("http://icecast.unitedradio.it/Radio105.mp3"), key("https://icecast.unitedradio.it/Radio105.mp3"));
        assert_eq!(key("http://stream.radyo45lik.com:4545/"), key("http://stream.radyo45lik.com:4545"));
        assert_eq!(key("https://breakz-high.rautemusik.fm/?ref=a"), key("https://breakz-high.rautemusik.fm/?ref=b"));
    }

    #[test]
    fn different_streams_differ() {
        // A proxy: the station is in the query.
        assert_ne!(
            key("https://breezeradio.com.cn/proxy/audio?url=https%3A%2F%2Fhitoradio.example%2Fplaylist.m3u8"),
            key("https://breezeradio.com.cn/proxy/audio?url=https%3A%2F%2Fstream.zeno.fm%2Fmqk26vrxshstv")
        );
        assert_ne!(key("https://breakz-high.rautemusik.fm/"), key("https://breakz-2012-high.rautemusik.fm/"));
        assert_ne!(key("https://stream.zeno.fm/abc"), key("https://stream.zeno.fm/def"));
        assert_ne!(key("http://x.example:8000/live"), key("http://x.example:8000/stream.mp3"));
        assert_ne!(key("http://x.example:8000/"), key("http://x.example:8002/"));
        // Mount names are case-sensitive on Icecast.
        assert_ne!(key("http://x.example/Live"), key("http://x.example/live"));
        assert!(stream_key("not a url").is_none());
    }

    fn c(uuid: &str, url: &str) -> Candidate {
        Candidate { uuid: uuid.into(), name: uuid.into(), url: url.into() }
    }

    #[test]
    fn picks_the_one_that_sends_titles_and_gives_it_the_best_rank() {
        let cands = vec![
            c("a26", "https://live.example:10997/stream?type=http"), // rank 1: no titles
            c("other", "https://other.example/live"),
            c("b572", "https://live.example:10997/;"), // sends titles
            c("c852", "https://live.example:10997/stream.nsv"),
        ];
        let g = groups(&cands);
        assert_eq!(g, vec![vec!["a26".to_string(), "b572".into(), "c852".into()]]);
        let ev = HashMap::from([("a26".to_string(), Evidence { titled: false, icy: false }), ("b572".to_string(), Evidence { titled: true, icy: true })]);
        let same = pick(&g, &ev, &HashSet::new());
        assert_eq!(same.get("a26").map(String::as_str), Some("b572"));
        assert_eq!(same.get("c852").map(String::as_str), Some("b572"));
        assert!(!same.contains_key("b572"));
        let eff: Vec<(usize, &str)> = effective(&cands, &same).into_iter().map(|(r, c)| (r, c.uuid.as_str())).collect();
        assert_eq!(eff, vec![(1, "b572"), (2, "other")]);
    }

    #[test]
    fn without_evidence_the_monitored_one_then_the_best_ranked() {
        let g = vec![vec!["x".to_string(), "y".into()]];
        assert_eq!(pick(&g, &HashMap::new(), &HashSet::new()).get("y").map(String::as_str), Some("x"));
        let watched = HashSet::from(["y".to_string()]);
        assert_eq!(pick(&g, &HashMap::new(), &watched).get("x").map(String::as_str), Some("y"));
    }
}
