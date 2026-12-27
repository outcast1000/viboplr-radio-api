//! Resource use for `/json/stats`: bytes transferred, and on Linux the
//! process's CPU and memory and the container's limits. Reads `/proc` and
//! cgroup v2 files directly, without extra dependencies.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Instant;

/// Counts bytes: a total, and a rolling last hour in one-minute buckets.
pub struct Meter {
    total: AtomicU64,
    /// (minute, bytes) per slot; a slot is reused when its minute is over an hour old.
    minutes: Mutex<[(i64, u64); 60]>,
}

impl Default for Meter {
    fn default() -> Self {
        Meter { total: AtomicU64::new(0), minutes: Mutex::new([(i64::MIN, 0); 60]) }
    }
}

impl Meter {
    pub fn add(&self, bytes: u64, now: i64) {
        if bytes == 0 {
            return;
        }
        self.total.fetch_add(bytes, Ordering::Relaxed);
        let minute = now.div_euclid(60);
        let mut m = self.minutes.lock().unwrap_or_else(|e| e.into_inner());
        let slot = &mut m[minute.rem_euclid(60) as usize];
        if slot.0 != minute {
            *slot = (minute, 0);
        }
        slot.1 += bytes;
    }

    pub fn total(&self) -> u64 {
        self.total.load(Ordering::Relaxed)
    }

    /// Bytes in the current minute and the 59 before it.
    pub fn last_hour(&self, now: i64) -> u64 {
        let minute = now.div_euclid(60);
        let m = self.minutes.lock().unwrap_or_else(|e| e.into_inner());
        m.iter().filter(|(at, _)| *at > minute - 60 && *at <= minute).map(|(_, b)| b).sum()
    }

    /// The last 60 minutes, oldest first; the current minute is the last.
    pub fn per_minute(&self, now: i64) -> Vec<u64> {
        let minute = now.div_euclid(60);
        let m = self.minutes.lock().unwrap_or_else(|e| e.into_inner());
        (minute - 59..=minute)
            .map(|at| {
                let slot = m[at.rem_euclid(60) as usize];
                if slot.0 == at { slot.1 } else { 0 }
            })
            .collect()
    }
}

/// Clock ticks per second for `/proc/self/stat`. `sysconf(_SC_CLK_TCK)` is 100
/// on every Linux this runs on; reading it would need libc.
const CLK_TCK: f64 = 100.0;

/// CPU seconds (user + system) from the contents of `/proc/self/stat`.
fn parse_stat_cpu(stat: &str) -> Option<f64> {
    // The command name (field 2) may contain spaces; fields after it start at 3.
    let rest = &stat[stat.rfind(')')? + 1..];
    let f: Vec<&str> = rest.split_whitespace().collect();
    let utime: f64 = f.get(11)?.parse().ok()?; // field 14
    let stime: f64 = f.get(12)?.parse().ok()?; // field 15
    Some((utime + stime) / CLK_TCK)
}

/// Resident memory in bytes from the contents of `/proc/self/status`.
fn parse_status_rss(status: &str) -> Option<u64> {
    let line = status.lines().find(|l| l.starts_with("VmRSS:"))?;
    let kb: u64 = line.split_whitespace().nth(1)?.parse().ok()?;
    Some(kb * 1024)
}

/// cgroup v2 `memory.max`: bytes, or `None` for "max" (no limit).
fn parse_memory_max(s: &str) -> Option<u64> {
    s.trim().parse().ok()
}

/// cgroup v2 `cpu.max` ("quota period"): CPUs, or `None` for "max" (no limit).
fn parse_cpu_max(s: &str) -> Option<f64> {
    let mut it = s.split_whitespace();
    let quota: f64 = it.next()?.parse().ok()?;
    let period: f64 = it.next()?.parse().ok()?;
    (period > 0.0).then(|| quota / period)
}

fn read(path: &str) -> Option<String> {
    std::fs::read_to_string(path).ok()
}

pub fn cpu_seconds() -> Option<f64> {
    parse_stat_cpu(&read("/proc/self/stat")?)
}

pub fn rss_bytes() -> Option<u64> {
    parse_status_rss(&read("/proc/self/status")?)
}

pub fn memory_limit_bytes() -> Option<u64> {
    parse_memory_max(&read("/sys/fs/cgroup/memory.max")?)
}

pub fn cpu_limit() -> Option<f64> {
    parse_cpu_max(&read("/sys/fs/cgroup/cpu.max")?)
}

/// Size of the SQLite database and its write-ahead log.
pub fn db_bytes(path: &str) -> Option<u64> {
    let size = |p: &str| std::fs::metadata(p).map(|m| m.len()).ok();
    Some(size(path)? + size(&format!("{path}-wal")).unwrap_or(0))
}

/// Bytes (received, sent) on all interfaces but loopback, from the contents of
/// `/proc/self/net/dev`.
fn parse_net_dev(dev: &str) -> Option<(u64, u64)> {
    let mut total = None;
    for line in dev.lines().skip(2) {
        let Some((name, rest)) = line.split_once(':') else { continue };
        if name.trim() == "lo" {
            continue;
        }
        let f: Vec<u64> = rest.split_whitespace().filter_map(|v| v.parse().ok()).collect();
        if let (Some(rx), Some(tx)) = (f.first(), f.get(8)) {
            let (r, t) = total.unwrap_or((0, 0));
            total = Some((r + rx, t + tx));
        }
    }
    total
}

/// Network traffic of this process's network namespace: (received, sent)
/// bytes since the interfaces came up. In a container that is exactly the
/// service's traffic, including TCP/TLS overhead and data a stream sent
/// before we closed it. Outside a container it is the whole machine's.
pub fn net_bytes() -> Option<(u64, u64)> {
    parse_net_dev(&read("/proc/self/net/dev")?)
}

/// Samples `net_bytes` every minute to give traffic over the last hour.
#[derive(Default)]
pub struct NetSampler {
    samples: Mutex<VecDeque<(i64, u64, u64)>>,
}

impl NetSampler {
    pub fn sample(&self, now: i64) {
        if let Some((rx, tx)) = net_bytes() {
            self.push(now, rx, tx);
        }
    }

    fn push(&self, now: i64, rx: u64, tx: u64) {
        let mut s = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        s.push_back((now, rx, tx));
        // Keep one sample older than an hour, as the start of the window.
        while s.len() > 2 && s[1].0 <= now - 3600 {
            s.pop_front();
        }
    }

    /// (received, sent, seconds covered) from the oldest sample in the last
    /// hour to the current reading `(now, rx, tx)`.
    fn window_to(&self, now: i64, rx: u64, tx: u64) -> Option<(u64, u64, i64)> {
        let s = self.samples.lock().unwrap_or_else(|e| e.into_inner());
        let &(t0, rx0, tx0) = s.iter().find(|(t, _, _)| *t >= now - 3600).or(s.front())?;
        Some((rx.saturating_sub(rx0), tx.saturating_sub(tx0), now - t0))
    }

    pub fn last_hour(&self, now: i64) -> Option<(u64, u64, i64)> {
        let (rx, tx) = net_bytes()?;
        self.window_to(now, rx, tx)
    }
}

/// CPU use over the last sampling interval, as a percentage of one CPU.
#[derive(Default)]
pub struct CpuSampler {
    state: Mutex<CpuState>,
}

#[derive(Default)]
struct CpuState {
    /// CPU seconds at the last sample, and when it was taken.
    last: Option<(f64, Instant)>,
    percent: Option<f64>,
}

impl CpuSampler {
    /// Call regularly (every minute).
    pub fn sample(&self) {
        let Some(cpu) = cpu_seconds() else { return };
        let now = Instant::now();
        let mut s = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((prev, at)) = s.last {
            let wall = now.duration_since(at).as_secs_f64();
            if wall > 0.0 {
                s.percent = Some((cpu - prev) / wall * 100.0);
            }
        }
        s.last = Some((cpu, now));
    }

    pub fn percent(&self) -> Option<f64> {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).percent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn meter_keeps_the_last_hour() {
        let m = Meter::default();
        let t0 = 1_800_000_000;
        m.add(100, t0);
        m.add(50, t0 + 30);
        m.add(10, t0 + 59 * 60);
        assert_eq!(m.last_hour(t0 + 59 * 60), 160);
        // An hour after the first minute, it drops out.
        assert_eq!(m.last_hour(t0 + 60 * 60), 10);
        // Its slot is reused for the new minute.
        m.add(7, t0 + 60 * 60);
        assert_eq!(m.last_hour(t0 + 60 * 60), 17);
        assert_eq!(m.last_hour(t0 + 3 * 3600), 0);
        assert_eq!(m.total(), 167);
        let series = m.per_minute(t0 + 60 * 60);
        assert_eq!(series.len(), 60);
        assert_eq!((series[0], series[58], series[59]), (0, 10, 7));
    }

    #[test]
    fn net_sampler_covers_the_last_hour() {
        let n = NetSampler::default();
        let t0 = 1_800_000_000;
        assert_eq!(n.window_to(t0, 1, 1), None);
        for i in 0..=90 {
            n.push(t0 + i * 60, 1000 * i as u64, 100 * i as u64);
        }
        // At minute 90 the window starts at minute 30.
        assert_eq!(n.window_to(t0 + 90 * 60, 90_000, 9_000), Some((60_000, 6_000, 3600)));
        assert!(n.samples.lock().unwrap().len() <= 62);
        // Shortly after a start the window is shorter; counters reset by a restart do not underflow.
        let m = NetSampler::default();
        m.push(t0, 5000, 500);
        assert_eq!(m.window_to(t0 + 30, 6000, 400), Some((1000, 0, 30)));
    }

    #[test]
    fn parses_proc_and_cgroup_files() {
        let dev = "Inter-|   Receive                                                |  Transmit
 face |bytes    packets errs drop fifo frame compressed multicast|bytes    packets errs drop fifo colls carrier compressed
    lo:    1000      10    0    0    0     0          0         0     1000      10    0    0    0     0       0          0
  eth0: 2142315    1600    0    0    0     0          0         0   141855    1200    0    0    0     0       0          0
  eth1:     100       1    0    0    0     0          0         0       50       1    0    0    0     0       0          0
";
        assert_eq!(parse_net_dev(dev), Some((2142415, 141905)));
        assert_eq!(parse_net_dev("header\nheader\n"), None);
        let stat = "1234 (viboplr radio) S 1 1234 1234 0 -1 4194560 2195 0 0 0 250 75 0 0 20 0 9 0 1000 25000000 3000 18446744073709551615";
        assert_eq!(parse_stat_cpu(stat), Some(3.25));
        assert_eq!(parse_stat_cpu("garbage"), None);
        let status = "Name:\tviboplr-radio-api\nVmPeak:\t   30000 kB\nVmRSS:\t   20480 kB\nThreads:\t9\n";
        assert_eq!(parse_status_rss(status), Some(20 * 1024 * 1024));
        assert_eq!(parse_memory_max("134217728\n"), Some(128 * 1024 * 1024));
        assert_eq!(parse_memory_max("max\n"), None);
        assert_eq!(parse_cpu_max("50000 100000\n"), Some(0.5));
        assert_eq!(parse_cpu_max("max 100000\n"), None);
    }
}
