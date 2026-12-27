//! What the admin pages show that the service doesn't otherwise keep: recent
//! log lines, scheduler events, rejected and doubtful titles, request and
//! check counts, and which unmonitored stations people ask about. Everything
//! is in memory and bounded; a restart starts it afresh.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tracing::field::{Field, Visit};
use tracing::{Event as TracingEvent, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

use crate::metrics::Meter;

pub const LOG_LINES: usize = 1000;
const EVENTS: usize = 2000;
const TITLE_SAMPLES: usize = 500;
/// Unmonitored uuids remembered by `Ops::wanted`.
const WANTED_MAX: usize = 5000;

/// A bounded list, newest last. Each item gets a sequence number so a page
/// can ask for what is new since the last one it saw.
pub struct Ring<T> {
    items: Mutex<VecDeque<(u64, T)>>,
    cap: usize,
    seq: AtomicU64,
}

impl<T: Clone> Ring<T> {
    pub fn new(cap: usize) -> Self {
        Ring { items: Mutex::new(VecDeque::with_capacity(cap.min(64))), cap, seq: AtomicU64::new(0) }
    }

    pub fn push(&self, item: T) {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let mut q = self.items.lock().unwrap_or_else(|e| e.into_inner());
        if q.len() >= self.cap {
            q.pop_front();
        }
        q.push_back((seq, item));
    }

    /// Up to `limit` items matching `keep`, newest first.
    pub fn newest(&self, limit: usize, keep: impl Fn(&T) -> bool) -> Vec<(u64, T)> {
        let q = self.items.lock().unwrap_or_else(|e| e.into_inner());
        q.iter().rev().filter(|(_, t)| keep(t)).take(limit).cloned().collect()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct LogLine {
    pub at: i64,
    pub level: &'static str,
    pub target: String,
    pub message: String,
}

/// Something that happened to one station: monitoring started or stopped,
/// tier 3 entered or left, a platform given up, an admin action.
#[derive(Debug, Clone, Serialize)]
pub struct Event {
    pub at: i64,
    pub uuid: String,
    pub name: String,
    pub kind: &'static str,
    pub detail: String,
}

/// A title worth a look: rejected as not a song, or accepted with a doubt.
#[derive(Debug, Clone, Serialize)]
pub struct TitleSample {
    pub at: i64,
    pub uuid: String,
    pub name: String,
    pub raw: String,
    pub artist: Option<String>,
    pub title: Option<String>,
    pub reason: &'static str,
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Wanted {
    pub count: u64,
    pub last_at: i64,
}

pub struct Ops {
    pub logs: Arc<Ring<LogLine>>,
    pub events: Ring<Event>,
    pub rejected: Ring<TitleSample>,
    pub doubtful: Ring<TitleSample>,
    /// API requests that reached the service (Cloudflare answers many itself).
    pub requests: Meter,
    /// Requests refused with 429.
    pub limited: Meter,
    /// Stream checks, and the failed ones.
    pub checks: Meter,
    pub check_failures: Meter,
    /// Requests per route.
    routes: Mutex<BTreeMap<String, u64>>,
    /// How on-demand lookups ended: the `source` of the answer, or the error.
    outcomes: Mutex<BTreeMap<&'static str, u64>>,
    wanted: Mutex<HashMap<String, Wanted>>,
}

impl Ops {
    pub fn new(logs: Arc<Ring<LogLine>>) -> Self {
        Ops {
            logs,
            events: Ring::new(EVENTS),
            rejected: Ring::new(TITLE_SAMPLES),
            doubtful: Ring::new(TITLE_SAMPLES),
            requests: Meter::default(),
            limited: Meter::default(),
            checks: Meter::default(),
            check_failures: Meter::default(),
            routes: Mutex::new(BTreeMap::new()),
            outcomes: Mutex::new(BTreeMap::new()),
            wanted: Mutex::new(HashMap::new()),
        }
    }

    pub fn event(&self, uuid: &str, name: &str, kind: &'static str, detail: impl Into<String>) {
        self.events.push(Event { at: crate::now_ts(), uuid: uuid.to_string(), name: name.to_string(), kind, detail: detail.into() });
    }

    pub fn route(&self, path: &str) {
        let mut m = self.routes.lock().unwrap_or_else(|e| e.into_inner());
        // Matched route patterns only, so the map stays as small as the router.
        *m.entry(path.to_string()).or_default() += 1;
    }

    pub fn routes(&self) -> BTreeMap<String, u64> {
        self.routes.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn outcome(&self, what: &'static str) {
        *self.outcomes.lock().unwrap_or_else(|e| e.into_inner()).entry(what).or_default() += 1;
    }

    pub fn outcomes(&self) -> BTreeMap<&'static str, u64> {
        self.outcomes.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    /// Someone asked about a station we don't monitor.
    pub fn want(&self, uuid: &str, now: i64) {
        let mut m = self.wanted.lock().unwrap_or_else(|e| e.into_inner());
        if m.len() >= WANTED_MAX && !m.contains_key(uuid) {
            // Forget the ones asked about once, then everything if that wasn't enough.
            m.retain(|_, w| w.count > 1);
            if m.len() >= WANTED_MAX {
                m.clear();
            }
        }
        let w = m.entry(uuid.to_string()).or_insert(Wanted { count: 0, last_at: now });
        w.count += 1;
        w.last_at = now;
    }

    /// The most asked about unmonitored stations.
    pub fn most_wanted(&self, limit: usize) -> Vec<(String, Wanted)> {
        let m = self.wanted.lock().unwrap_or_else(|e| e.into_inner());
        let mut v: Vec<_> = m.iter().map(|(u, w)| (u.clone(), *w)).collect();
        v.sort_by(|a, b| b.1.count.cmp(&a.1.count).then(b.1.last_at.cmp(&a.1.last_at)));
        v.truncate(limit);
        v
    }
}

/// A `tracing` layer that keeps the latest log lines for the admin pages.
pub struct LogLayer(pub Arc<Ring<LogLine>>);

#[derive(Default)]
struct Fields {
    message: String,
    rest: String,
}

impl Visit for Fields {
    fn record_str(&mut self, field: &Field, value: &str) {
        if field.name() == "message" {
            self.message.push_str(value);
        } else {
            let _ = write!(self.rest, " {}={}", field.name(), value);
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn std::fmt::Debug) {
        if field.name() == "message" {
            let _ = write!(self.message, "{value:?}");
        } else {
            let _ = write!(self.rest, " {}={:?}", field.name(), value);
        }
    }
}

impl<S: Subscriber> Layer<S> for LogLayer {
    fn on_event(&self, event: &TracingEvent<'_>, _ctx: Context<'_, S>) {
        let meta = event.metadata();
        let mut f = Fields::default();
        event.record(&mut f);
        let mut message = f.message;
        message.push_str(&f.rest);
        if message.len() > 2000 {
            let mut end = 2000;
            while !message.is_char_boundary(end) {
                end -= 1;
            }
            message.truncate(end);
        }
        self.0.push(LogLine { at: crate::now_ts(), level: meta.level().as_str(), target: meta.target().to_string(), message });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_keeps_the_newest() {
        let r = Ring::new(3);
        for i in 0..5 {
            r.push(i);
        }
        let v: Vec<i32> = r.newest(10, |_| true).into_iter().map(|(_, x)| x).collect();
        assert_eq!(v, vec![4, 3, 2]);
        let odd: Vec<u64> = r.newest(10, |x| x % 2 == 1).into_iter().map(|(s, _)| s).collect();
        assert_eq!(odd, vec![4], "sequence numbers count every push");
    }

    #[test]
    fn wanted_stays_bounded() {
        let ops = Ops::new(Arc::new(Ring::new(1)));
        ops.want("a", 1);
        ops.want("a", 2);
        for i in 0..WANTED_MAX {
            ops.want(&format!("x{i}"), 3);
        }
        let top = ops.most_wanted(1);
        assert_eq!(top[0].0, "a");
        assert_eq!(top[0].1.count, 2);
        assert!(ops.wanted.lock().unwrap().len() <= WANTED_MAX);
    }
}
