//! Per-IP token buckets with temporary bans. IPv6 clients are grouped by /64,
//! since one machine usually owns a whole /64.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const MAX_ENTRIES: usize = 200_000;

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Kind {
    Request,
    /// A request that may start a live check of an unmonitored station.
    Live,
}

struct Bucket {
    tokens: f64,
    last: Instant,
}

impl Bucket {
    fn new(cap: f64, now: Instant) -> Self {
        Bucket { tokens: cap, last: now }
    }
    /// Refills at `cap` per minute; takes one token. Err: seconds until one is available.
    fn take(&mut self, cap: f64, now: Instant) -> Result<(), u64> {
        let rate = cap / 60.0;
        self.tokens = (self.tokens + now.duration_since(self.last).as_secs_f64() * rate).min(cap);
        self.last = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Ok(())
        } else {
            Err(((1.0 - self.tokens) / rate).ceil().max(1.0) as u64)
        }
    }
}

struct Entry {
    req: Bucket,
    live: Bucket,
    rejects: u32,
    rejects_since: Instant,
    banned_until: Option<Instant>,
    seen: Instant,
}

pub struct Limiter {
    map: Mutex<HashMap<IpAddr, Entry>>,
    global_live: Mutex<Bucket>,
    per_min: f64,
    live_per_min: f64,
    global_live_per_min: f64,
    ban_after: u32,
    ban_window: Duration,
    ban_duration: Duration,
}

pub enum Verdict {
    Allow,
    /// Too many requests; retry after this many seconds.
    Limited(u64),
    Banned(u64),
}

pub fn key(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
            Some(v4) => IpAddr::V4(v4),
            None => {
                let s = v6.segments();
                IpAddr::V6(std::net::Ipv6Addr::new(s[0], s[1], s[2], s[3], 0, 0, 0, 0))
            }
        },
        v4 => v4,
    }
}

impl Limiter {
    pub fn new(per_min: u32, live_per_min: u32, global_live_per_min: u32, ban_after: u32, ban_window: Duration, ban_duration: Duration) -> Self {
        let now = Instant::now();
        Limiter {
            map: Mutex::new(HashMap::new()),
            global_live: Mutex::new(Bucket::new(global_live_per_min as f64, now)),
            per_min: per_min.max(1) as f64,
            live_per_min: live_per_min.max(1) as f64,
            global_live_per_min: global_live_per_min.max(1) as f64,
            ban_after,
            ban_window,
            ban_duration,
        }
    }

    pub fn check(&self, ip: IpAddr, kind: Kind) -> Verdict {
        let now = Instant::now();
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= MAX_ENTRIES && !map.contains_key(&key(ip)) {
            Self::evict(&mut map, now, Duration::from_secs(60));
        }
        let e = map.entry(key(ip)).or_insert_with(|| Entry {
            req: Bucket::new(self.per_min, now),
            live: Bucket::new(self.live_per_min, now),
            rejects: 0,
            rejects_since: now,
            banned_until: None,
            seen: now,
        });
        e.seen = now;
        if let Some(until) = e.banned_until {
            if until > now {
                return Verdict::Banned(until.duration_since(now).as_secs().max(1));
            }
            e.banned_until = None;
            e.rejects = 0;
        }
        let res = match kind {
            Kind::Request => e.req.take(self.per_min, now),
            Kind::Live => e.live.take(self.live_per_min, now),
        };
        match res {
            Ok(()) => Verdict::Allow,
            Err(retry) => {
                if kind == Kind::Live {
                    // Running out of live checks is normal; cached data is served instead.
                    return Verdict::Limited(retry);
                }
                if now.duration_since(e.rejects_since) > self.ban_window {
                    e.rejects = 0;
                    e.rejects_since = now;
                }
                e.rejects += 1;
                if self.ban_after > 0 && e.rejects >= self.ban_after {
                    e.banned_until = Some(now + self.ban_duration);
                    tracing::warn!(ip = %key(ip), "banned for {}s after repeated rate limiting", self.ban_duration.as_secs());
                    return Verdict::Banned(self.ban_duration.as_secs());
                }
                Verdict::Limited(retry)
            }
        }
    }

    /// The service-wide budget for live checks of unmonitored stations.
    pub fn take_global_live(&self) -> bool {
        let mut b = self.global_live.lock().unwrap_or_else(|e| e.into_inner());
        b.take(self.global_live_per_min, Instant::now()).is_ok()
    }

    pub fn cleanup(&self) {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        Self::evict(&mut map, Instant::now(), Duration::from_secs(600));
    }

    fn evict(map: &mut HashMap<IpAddr, Entry>, now: Instant, idle: Duration) {
        map.retain(|_, e| e.banned_until.is_some_and(|u| u > now) || now.duration_since(e.seen) < idle);
    }

    pub fn tracked(&self) -> (usize, usize) {
        let now = Instant::now();
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        (map.len(), map.values().filter(|e| e.banned_until.is_some_and(|u| u > now)).count())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_then_bans() {
        let l = Limiter::new(5, 2, 10, 3, Duration::from_secs(60), Duration::from_secs(60));
        let ip: IpAddr = "203.0.113.7".parse().unwrap();
        for _ in 0..5 {
            assert!(matches!(l.check(ip, Kind::Request), Verdict::Allow));
        }
        assert!(matches!(l.check(ip, Kind::Request), Verdict::Limited(_)));
        assert!(matches!(l.check(ip, Kind::Request), Verdict::Limited(_)));
        assert!(matches!(l.check(ip, Kind::Request), Verdict::Banned(_)));
        // Others are unaffected.
        assert!(matches!(l.check("203.0.113.8".parse().unwrap(), Kind::Request), Verdict::Allow));
    }

    #[test]
    fn ipv6_grouped_by_64() {
        assert_eq!(key("2001:db8:1:2:aaaa::1".parse().unwrap()), key("2001:db8:1:2:bbbb::9".parse().unwrap()));
        assert_ne!(key("2001:db8:1:2::1".parse().unwrap()), key("2001:db8:1:3::1".parse().unwrap()));
    }
}
