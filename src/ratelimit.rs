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
    /// Requests and refusals since this entry was created.
    requests: u64,
    refused: u64,
    first: Instant,
}

/// One client, as the admin pages show it.
#[derive(Debug, Clone, serde::Serialize)]
pub struct Client {
    /// The address, or the /64 for IPv6.
    pub key: String,
    pub requests: u64,
    pub refused: u64,
    /// Seconds since its first and its latest request.
    pub first_s: u64,
    pub seen_s: u64,
    /// Seconds left of its ban.
    pub banned_s: Option<u64>,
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
            requests: 0,
            refused: 0,
            first: now,
        });
        e.seen = now;
        if kind == Kind::Request {
            e.requests += 1;
        }
        if let Some(until) = e.banned_until {
            if until > now {
                e.refused += 1;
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
                e.refused += 1;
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

    /// The clients with the most requests, and every banned one.
    pub fn top(&self, limit: usize) -> Vec<Client> {
        let now = Instant::now();
        let map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let client = |ip: &IpAddr, e: &Entry| Client {
            key: match ip {
                IpAddr::V6(_) => format!("{ip}/64"),
                v4 => v4.to_string(),
            },
            requests: e.requests,
            refused: e.refused,
            first_s: now.duration_since(e.first).as_secs(),
            seen_s: now.duration_since(e.seen).as_secs(),
            banned_s: e.banned_until.filter(|u| *u > now).map(|u| u.duration_since(now).as_secs().max(1)),
        };
        let mut all: Vec<(&IpAddr, &Entry)> = map.iter().collect();
        all.sort_by_key(|(_, e)| std::cmp::Reverse(e.requests));
        let mut out: Vec<Client> = all.iter().take(limit).map(|(ip, e)| client(ip, e)).collect();
        out.extend(all.iter().skip(limit).filter(|(_, e)| e.banned_until.is_some_and(|u| u > now)).map(|(ip, e)| client(ip, e)));
        out
    }

    /// Lifts a ban. `key` is as `top` shows it; `None` lifts every ban.
    /// Returns how many were lifted.
    pub fn unban(&self, key: Option<&str>) -> usize {
        let target: Option<IpAddr> = match key {
            Some(k) => match k.trim_end_matches("/64").parse() {
                Ok(ip) => Some(self::key(ip)),
                Err(_) => return 0,
            },
            None => None,
        };
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        let mut n = 0;
        for (ip, e) in map.iter_mut() {
            if target.is_none_or(|t| t == *ip) && e.banned_until.take().is_some() {
                e.rejects = 0;
                n += 1;
            }
        }
        n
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
    fn lists_and_unbans_clients() {
        let l = Limiter::new(2, 2, 10, 2, Duration::from_secs(60), Duration::from_secs(60));
        let ip: IpAddr = "2001:db8:1:2::7".parse().unwrap();
        for _ in 0..4 {
            l.check(ip, Kind::Request);
        }
        l.check("203.0.113.9".parse().unwrap(), Kind::Request);
        let top = l.top(10);
        assert_eq!(top[0].key, "2001:db8:1:2::/64");
        assert_eq!((top[0].requests, top[0].refused), (4, 2));
        assert!(top[0].banned_s.is_some());
        assert_eq!(l.unban(Some("2001:db8:1:2::/64")), 1);
        assert!(l.top(10)[0].banned_s.is_none());
        assert_eq!(l.unban(Some("nonsense")), 0);
    }

    #[test]
    fn ipv6_grouped_by_64() {
        assert_eq!(key("2001:db8:1:2:aaaa::1".parse().unwrap()), key("2001:db8:1:2:bbbb::9".parse().unwrap()));
        assert_ne!(key("2001:db8:1:2::1".parse().unwrap()), key("2001:db8:1:3::1".parse().unwrap()));
    }
}
