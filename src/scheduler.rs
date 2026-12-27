//! Checks the monitored stations.
//!
//! Radio Browser's top list gives the candidates, in rank order. They are
//! monitored from the top down while the checks they are expected to need fit
//! in `check_budget_per_h` (`rebalance`). A station's tier sets how often it
//! is checked:
//!
//! - tier 1, every `tier1_interval`: its title changed within `tier2_after`;
//! - tier 2, every `tier2_interval`: it has not changed since;
//! - tier 3, every `tier3_interval`: it sent no title for `tier3_after`, or
//!   failed `tier3_fails` checks in a row. Status only: HLS streams, streams
//!   without metadata, dead ones. A title brings it back to tier 1.
//!
//! Tier 3 stations cost little, so the budget they free goes to stations
//! further down the list.
//!
//! A stream listed more than once is monitored once (`dupes.rs`): the
//! candidate checked for it takes the rank of its best listed duplicate.
//!
//! Stations on a platform with its own metadata endpoint (`platforms.rs`)
//! get their titles from it on the same tiers, or as soon as the current
//! song ends when the platform says when that is. Their stream is checked
//! only every `tier3_interval`, for status, so they cost the budget as
//! little as tier 3 stations. After `PLATFORM_FAILS_MAX` failures in a row a
//! station goes back to ICY checks.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::config::Config;
use crate::db::WatchState;
use crate::platforms::{Meta, Source};
use crate::{now_ts, AppState};

/// How often the monitored set is re-fitted to the budget.
const REBALANCE_EVERY_S: i64 = 60;
/// Stop monitoring only when expected checks exceed the budget by this much,
/// so tier changes don't keep adding and dropping the same stations.
const EVICT_ABOVE: f64 = 1.1;
/// At most this many candidates are looked up per rebalance.
const ADMIT_LOOKUP_MAX: usize = 500;
/// Weight of the latest check in `Watched::rate`.
const RATE_SMOOTHING: f64 = 0.1;
/// Platform failures in a row before a station goes back to ICY checks.
const PLATFORM_FAILS_MAX: u32 = 3;
/// Check a platform this long after the song it reported should end...
const SONG_END_GRACE_S: i64 = 10;
/// ...but never sooner than this after the previous check.
const MIN_PLATFORM_INTERVAL_S: i64 = 60;
/// A station that never sent a title goes to tier 3 only after this many
/// checks, so one failed on-demand check long ago doesn't count.
const CHECKS_BEFORE_TIER3: i64 = 10;

#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub uuid: String,
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct Watched {
    pub name: String,
    pub url: String,
    /// Position in the top list, from 1.
    pub rank: usize,
    pub next_at: i64,
    pub last_change_at: i64,
    pub last_title_at: i64,
    /// Failed checks in a row.
    pub fails: u32,
    /// Checks per hour it needs while in tier 1 or 2: a moving average,
    /// since a music station moves between the two all the time.
    pub rate: f64,
    /// Where its titles come from.
    pub source: Source,
    pub platform_fails: u32,
    /// Next stream (status) check, for stations whose titles come from a
    /// platform; `next_at` is then the next platform check.
    pub status_at: i64,
    pub running: bool,
    /// It has sent a title at some point (the database knows of one, or a
    /// check since saw one).
    pub titled: bool,
}

/// What a due station needs.
#[derive(Debug, Clone, PartialEq)]
pub enum Job {
    /// Check the stream; `title`: and take its title from it.
    Stream { title: bool },
    Platform(Source),
}

impl Watched {
    /// A station we start to monitor, with what the database knows of it.
    pub fn new(c: &Candidate, rank: usize, s: &WatchState, cfg: &Config, now: i64) -> Self {
        let last_title_at = match s.last_title_at {
            Some(t) => t,
            None if s.checks >= CHECKS_BEFORE_TIER3 => s.first_check.unwrap_or(now),
            // Not enough evidence yet: give it `tier3_after` to send a title.
            None => now,
        };
        let mut w = Watched {
            name: c.name.clone(),
            url: c.url.clone(),
            rank,
            next_at: now,
            last_change_at: s.since.unwrap_or(now).min(now),
            last_title_at: last_title_at.min(now),
            fails: s.fails,
            // What it needed lately, if we checked it then; tier 1 otherwise.
            rate: if s.checks_3h >= 3 { (s.checks_3h as f64 / 3.0).clamp(cost(cfg, 2), cost(cfg, 1)) } else { cost(cfg, 1) },
            source: if cfg.platforms { crate::platforms::detect(&c.url) } else { Source::Icy },
            platform_fails: 0,
            status_at: now,
            running: false,
            titled: s.last_title_at.is_some(),
        };
        // Spread the first checks over one interval (at most a tier 1 one).
        let spread = interval(cfg, w.tier(cfg, now)).min(cfg.tier1_interval).as_secs().max(1) as i64;
        w.next_at = now + fastrand::i64(0..spread);
        w.status_at = now + fastrand::i64(0..cfg.tier1_interval.as_secs().max(1) as i64);
        w
    }

    /// The candidate's details changed (daily refresh).
    pub fn update(&mut self, c: &Candidate, rank: usize, cfg: &Config) {
        self.rank = rank;
        self.name.clone_from(&c.name);
        if self.url != c.url {
            self.url.clone_from(&c.url);
            self.source = if cfg.platforms { crate::platforms::detect(&c.url) } else { Source::Icy };
            self.platform_fails = 0;
        }
    }

    /// What it needs now, if anything.
    pub fn due(&self, now: i64) -> Option<Job> {
        if self.running {
            None
        } else if self.next_at <= now {
            Some(match &self.source {
                Source::Icy => Job::Stream { title: true },
                src => Job::Platform(src.clone()),
            })
        } else if self.source != Source::Icy && self.status_at <= now {
            Some(Job::Stream { title: false })
        } else {
            None
        }
    }

    /// Whether a title check should read one more ICY metadata block after an
    /// empty one: only for a station that sends titles, so one that never does
    /// costs no extra traffic.
    pub fn second_block(&self, cfg: &Config, now: i64) -> bool {
        self.titled && self.tier(cfg, now) < 3
    }

    /// Why it is in tier 3: "failing" or "no title"; `None` when it isn't.
    pub fn tier3_reason(&self, cfg: &Config, now: i64) -> Option<&'static str> {
        if self.fails >= cfg.tier3_fails.max(1) {
            Some("failing")
        } else if now - self.last_title_at >= cfg.tier3_after.as_secs() as i64 {
            Some("no title")
        } else {
            None
        }
    }

    pub fn tier(&self, cfg: &Config, now: i64) -> u8 {
        if self.fails >= cfg.tier3_fails.max(1) || now - self.last_title_at >= cfg.tier3_after.as_secs() as i64 {
            3
        } else if now - self.last_change_at >= cfg.tier2_after.as_secs() as i64 {
            2
        } else {
            1
        }
    }

    /// Stream checks per hour it is expected to need, for the budget.
    /// Platform checks aren't counted: they read a few hundred bytes.
    pub fn expected(&self, cfg: &Config, now: i64) -> f64 {
        if self.source != Source::Icy {
            return cost(cfg, 3);
        }
        match self.tier(cfg, now) {
            3 => cost(cfg, 3),
            _ => self.rate,
        }
    }

    /// Records a stream check and schedules the next one.
    pub fn stream_checked(&mut self, out: crate::Outcome, cfg: &Config, now: i64) {
        if out.ok {
            self.fails = 0;
        } else {
            self.fails = self.fails.saturating_add(1);
        }
        if self.source == Source::Icy {
            self.saw(out, now);
            self.schedule(cfg, now, None);
        } else {
            self.status_at = now + cfg.tier3_interval.as_secs() as i64;
            // A stream that works again takes the station out of tier 3:
            // don't leave its next title check an hour away.
            let soon = now + interval(cfg, self.tier(cfg, now)).as_secs() as i64;
            self.next_at = self.next_at.min(soon);
        }
        self.running = false;
    }

    /// Records a platform check and schedules the next one.
    pub fn platform_checked(&mut self, res: Result<(crate::Outcome, Meta), String>, cfg: &Config, now: i64) {
        match res {
            Ok((out, meta)) => {
                self.platform_fails = 0;
                if let (Some(m), Source::Triton(mount)) = (meta.mount, &mut self.source) {
                    *mount = m;
                }
                self.saw(out, now);
                self.schedule(cfg, now, meta.ends_at);
            }
            Err(e) => {
                self.platform_fails += 1;
                if self.platform_fails >= PLATFORM_FAILS_MAX {
                    tracing::info!("{}: {} failed {} times ({e}); back to ICY checks", self.name, self.source.name(), self.platform_fails);
                    self.source = Source::Icy;
                    self.next_at = now;
                } else {
                    self.schedule(cfg, now, None);
                }
            }
        }
        self.running = false;
    }

    fn saw(&mut self, out: crate::Outcome, now: i64) {
        if out.changed {
            self.last_change_at = now;
        }
        if out.title {
            self.last_title_at = now;
            self.titled = true;
        }
    }

    /// Next title check: by tier, or soon after the current song ends.
    fn schedule(&mut self, cfg: &Config, now: i64, ends_at: Option<i64>) {
        let tier = self.tier(cfg, now);
        if tier < 3 && self.source == Source::Icy {
            self.rate += (cost(cfg, tier) - self.rate) * RATE_SMOOTHING;
        }
        self.next_at = now + interval(cfg, tier).as_secs() as i64;
        if let Some(end) = ends_at.filter(|_| tier < 3) {
            self.next_at = self.next_at.min((end + SONG_END_GRACE_S).max(now + MIN_PLATFORM_INTERVAL_S));
        }
    }
}

pub fn interval(cfg: &Config, tier: u8) -> Duration {
    match tier {
        1 => cfg.tier1_interval,
        2 => cfg.tier2_interval,
        _ => cfg.tier3_interval,
    }
}

/// Checks per hour a station in this tier is expected to need.
pub fn cost(cfg: &Config, tier: u8) -> f64 {
    3600.0 / interval(cfg, tier).as_secs().max(1) as f64
}

/// How many of `costs`, taken in order, fit in what is left of `budget`
/// (0 = no limit). Stops at the first that doesn't, to keep rank order.
fn fit(budget: f64, mut used: f64, costs: &[f64]) -> usize {
    if budget <= 0.0 {
        return costs.len();
    }
    for (i, c) in costs.iter().enumerate() {
        if used + c > budget {
            return i;
        }
        used += c;
    }
    costs.len()
}

/// How many of `costs` (lowest ranked first) to drop: none until `used`
/// exceeds the budget by `EVICT_ABOVE`, then enough to get back under it.
fn evictions(budget: f64, mut used: f64, costs: &[f64]) -> usize {
    if budget <= 0.0 || used <= budget * EVICT_ABOVE {
        return 0;
    }
    for (i, c) in costs.iter().enumerate() {
        if used <= budget {
            return i;
        }
        used -= c;
    }
    costs.len()
}

#[derive(Debug, Clone, Default)]
pub struct Summary {
    pub tiers: [usize; 3],
    /// Stations per title source.
    pub sources: std::collections::BTreeMap<&'static str, usize>,
    /// Expected scheduled checks per hour.
    pub checks_per_h: f64,
}

pub async fn summary(st: &AppState) -> Summary {
    let now = now_ts();
    let w = st.watched.read().await;
    let mut s = Summary::default();
    for x in w.values() {
        let t = x.tier(&st.cfg, now);
        s.tiers[t as usize - 1] += 1;
        s.checks_per_h += x.expected(&st.cfg, now);
        *s.sources.entry(x.source.name()).or_default() += 1;
    }
    s
}

/// Fits the monitored set to the budget: drops the lowest ranked stations
/// when it is well over, and adds the next candidates while they fit.
pub async fn rebalance(st: &Arc<AppState>) {
    let cfg = &st.cfg;
    let budget = st.check_budget() as f64;
    let now = now_ts();
    let (pinned, excluded) = {
        let o = st.overrides();
        (o.pinned.clone(), o.excluded.clone())
    };

    {
        let mut w = st.watched.write().await;
        let gone: Vec<String> = w.keys().filter(|u| excluded.contains(*u)).cloned().collect();
        for u in gone {
            if let Some(x) = w.remove(&u) {
                st.ops.event(&u, &x.name, "dropped", "excluded");
            }
        }
    }
    admit_pinned(st, &pinned, now).await;

    let used = summary(st).await.checks_per_h;
    {
        let mut w = st.watched.write().await;
        // Pinned stations are never dropped for the budget.
        let mut by_rank: Vec<(usize, String, f64)> =
            w.iter().filter(|(u, _)| !pinned.contains_key(*u)).map(|(u, x)| (x.rank, u.clone(), x.expected(cfg, now))).collect();
        by_rank.sort_by_key(|x| std::cmp::Reverse(x.0));
        let costs: Vec<f64> = by_rank.iter().map(|x| x.2).collect();
        let n = evictions(budget, used, &costs);
        if n > 0 {
            for (_, u, _) in &by_rank[..n] {
                if let Some(x) = w.remove(u) {
                    st.ops.event(u, &x.name, "dropped", format!("over the check budget (rank {})", x.rank));
                }
            }
            tracing::info!("over the check budget ({used:.0}/h of {budget:.0}): stopped monitoring {n} stations, now {}", w.len());
            return;
        }
    }

    // The next candidates, enough to fill the room if they all landed in tier 1.
    let room = budget - used;
    let want = if budget <= 0.0 {
        usize::MAX
    } else if room < cost(cfg, 3) {
        return;
    } else {
        (room / cost(cfg, 1)).ceil() as usize + 5
    };
    let next: Vec<(usize, Candidate)> = {
        let cands = st.candidates.read().await;
        let same = st.same_stream.read().unwrap_or_else(|e| e.into_inner()).clone();
        let w = st.watched.read().await;
        crate::dupes::effective(&cands, &same)
            .into_iter()
            .filter(|(_, c)| !w.contains_key(&c.uuid) && !excluded.contains(&c.uuid))
            .take(want.min(ADMIT_LOOKUP_MAX))
            .map(|(rank, c)| (rank, c.clone()))
            .collect()
    };
    if next.is_empty() {
        return;
    }
    let states = match st.db.watch_state(next.iter().map(|(_, c)| c.uuid.clone()).collect(), now).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("reading station state: {e}");
            return;
        }
    };
    let now = now_ts();
    let new: Vec<(String, Watched)> = next
        .iter()
        .map(|(rank, c)| (c.uuid.clone(), Watched::new(c, *rank, states.get(&c.uuid).unwrap_or(&WatchState::default()), cfg, now)))
        .collect();
    let costs: Vec<f64> = new.iter().map(|(_, x)| x.expected(cfg, now)).collect();

    let mut w = st.watched.write().await;
    // Recount under the lock: checks may have changed tiers meanwhile.
    let used: f64 = w.values().map(|x| x.expected(cfg, now)).sum();
    let n = fit(budget, used, &costs);
    let before = w.len();
    for (u, x) in new.into_iter().take(n) {
        // Not while filling the set at startup: that would be hundreds of events.
        if before > 0 && !w.contains_key(&u) {
            st.ops.event(&u, &x.name, "monitored", format!("rank {}", x.rank));
        }
        w.entry(u).or_insert(x);
    }
    if w.len() > before {
        tracing::info!("monitoring {} more stations, now {}", w.len() - before, w.len());
    }
}

/// Starts monitoring the pinned stations that aren't yet, whatever the budget.
async fn admit_pinned(st: &Arc<AppState>, pinned: &HashMap<String, Candidate>, now: i64) {
    let missing: Vec<Candidate> = {
        let w = st.watched.read().await;
        pinned.values().filter(|c| !w.contains_key(&c.uuid)).cloned().collect()
    };
    if missing.is_empty() {
        return;
    }
    let states = match st.db.watch_state(missing.iter().map(|c| c.uuid.clone()).collect(), now).await {
        Ok(s) => s,
        Err(e) => {
            tracing::error!("reading station state: {e}");
            return;
        }
    };
    let ranks: HashMap<String, usize> = {
        let cands = st.candidates.read().await;
        let same = st.same_stream.read().unwrap_or_else(|e| e.into_inner()).clone();
        crate::dupes::effective(&cands, &same).into_iter().map(|(r, c)| (c.uuid.clone(), r)).collect()
    };
    let mut w = st.watched.write().await;
    for c in missing {
        // Rank 0: pinned from outside the top list.
        let rank = ranks.get(&c.uuid).copied().unwrap_or(0);
        let x = Watched::new(&c, rank, states.get(&c.uuid).unwrap_or(&WatchState::default()), &st.cfg, now);
        st.ops.event(&c.uuid, &c.name, "monitored", "pinned");
        w.entry(c.uuid.clone()).or_insert(x);
    }
}

/// Loads the top list from Radio Browser (or from the database when it is
/// fresh enough or Radio Browser is unreachable), then fits the monitored
/// set to it.
pub async fn refresh_top(st: &Arc<AppState>, force: bool) {
    let now = now_ts();
    let stored = st.db.top_stations().await.unwrap_or_default();
    // A list much shorter than TOP_N was fetched with a smaller setting.
    let fresh = stored.len() >= st.cfg.top_n * 9 / 10 && stored.first().is_some_and(|s| now - s.fetched_at < st.cfg.top_refresh.as_secs() as i64);
    let stations = if fresh && !force {
        stored
    } else {
        match st.rb.top(st.cfg.top_n).await {
            Ok(list) => {
                let mut seen = std::collections::HashSet::new();
                let list: Vec<_> = list.into_iter().filter(|s| seen.insert(s.stationuuid.clone())).collect();
                if let Err(e) = st.db.replace_top(list, now).await {
                    tracing::error!("saving the top list: {e}");
                }
                st.db.top_stations().await.unwrap_or_default()
            }
            Err(e) => {
                tracing::warn!("Radio Browser top list failed ({e}); using the stored list");
                stored
            }
        }
    };

    let cands: Vec<Candidate> = stations.into_iter().map(|s| Candidate { uuid: s.uuid, name: s.name, url: s.url }).collect();
    // The same stream listed more than once: check one of each (dupes.rs).
    let groups = crate::dupes::groups(&cands);
    let evidence = match st.db.stream_evidence(groups.iter().flatten().cloned().collect()).await {
        Ok(e) => e,
        Err(e) => {
            tracing::error!("reading stream evidence: {e}");
            HashMap::new()
        }
    };
    let watched_now: std::collections::HashSet<String> = st.watched.read().await.keys().cloned().collect();
    let same = crate::dupes::pick(&groups, &evidence, &watched_now);
    {
        let mut w = st.watched.write().await;
        let ranks: HashMap<&str, (usize, &Candidate)> = crate::dupes::effective(&cands, &same).into_iter().map(|(r, c)| (c.uuid.as_str(), (r, c))).collect();
        let pinned: std::collections::HashSet<String> = st.overrides().pinned.keys().cloned().collect();
        let names: HashMap<&str, &str> = cands.iter().map(|c| (c.uuid.as_str(), c.name.as_str())).collect();
        w.retain(|u, x| {
            let keep = ranks.contains_key(u.as_str()) || pinned.contains(u);
            if !keep {
                let why = match same.get(u) {
                    Some(k) => format!("same stream as {}", names.get(k.as_str()).copied().unwrap_or(k)),
                    None => "left the top list".to_string(),
                };
                st.ops.event(u, &x.name, "dropped", why);
            }
            keep
        });
        for (u, x) in w.iter_mut() {
            match ranks.get(u.as_str()) {
                Some(&(rank, c)) => x.update(c, rank, &st.cfg),
                None => x.rank = 0,
            }
        }
    }
    tracing::info!("{} candidate stations, {} of them duplicates of others ({} streams listed more than once)", cands.len(), same.len(), groups.len());
    *st.same_stream.write().unwrap_or_else(|e| e.into_inner()) = same;
    *st.candidates.write().await = cands;
    rebalance(st).await;
}

pub async fn run(st: Arc<AppState>) {
    let sem = Arc::new(Semaphore::new(st.cfg.check_concurrency.max(1)));
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut rebalanced_at = now_ts();
    loop {
        tick.tick().await;
        let now = now_ts();
        if now - rebalanced_at >= REBALANCE_EVERY_S {
            rebalanced_at = now;
            rebalance(&st).await;
        }
        let due: Vec<(String, String, String, Job, bool)> = {
            let w = st.watched.read().await;
            let mut due: Vec<_> = w
                .iter()
                .filter_map(|(u, x)| x.due(now).map(|job| (x.next_at.min(x.status_at), u.clone(), x.name.clone(), x.url.clone(), job, x.second_block(&st.cfg, now))))
                .collect();
            due.sort_by_key(|d| d.0);
            due.into_iter().map(|(_, u, n, url, job, second)| (u, n, url, job, second)).collect()
        };
        for (uuid, name, url, job, second_block) in due {
            let Ok(permit) = sem.clone().try_acquire_owned() else { break };
            if let Some(x) = st.watched.write().await.get_mut(&uuid) {
                x.running = true;
            }
            let st = st.clone();
            tokio::spawn(async move {
                match job {
                    Job::Stream { title } => {
                        let out = crate::check_station(&st, &uuid, &name, &url, true, title, title && second_block).await;
                        if let Some(x) = st.watched.write().await.get_mut(&uuid) {
                            let t = now_ts();
                            let before = x.tier3_reason(&st.cfg, t);
                            x.stream_checked(out, &st.cfg, t);
                            tier3_event(&st, &uuid, x, before, t);
                        }
                        st.stats.scheduled_checks.fetch_add(1, Ordering::Relaxed);
                    }
                    Job::Platform(src) => {
                        let res = crate::check_platform(&st, &uuid, &name, &src, true).await;
                        let err = res.as_ref().err().cloned();
                        if let Some(x) = st.watched.write().await.get_mut(&uuid) {
                            let t = now_ts();
                            let before = x.tier3_reason(&st.cfg, t);
                            x.platform_checked(res, &st.cfg, t);
                            if x.source == Source::Icy {
                                st.ops.event(&uuid, &name, "platform", format!("{} failed {PLATFORM_FAILS_MAX} times ({}); back to ICY checks", src.name(), err.unwrap_or_default()));
                            }
                            tier3_event(&st, &uuid, x, before, t);
                        }
                    }
                }
                drop(permit);
            });
        }
    }
}

/// An event when a check moved the station into or out of tier 3.
fn tier3_event(st: &AppState, uuid: &str, x: &Watched, before: Option<&'static str>, now: i64) {
    match (before, x.tier3_reason(&st.cfg, now)) {
        (None, Some(why)) => st.ops.event(uuid, &x.name, "tier 3", why),
        (Some(_), None) => st.ops.event(uuid, &x.name, "tier 3 left", format!("tier {}", x.tier(&st.cfg, now))),
        _ => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Outcome;

    fn cfg() -> Config {
        let mut c = Config::from_env();
        c.platforms = true;
        c.tier1_interval = Duration::from_secs(180);
        c.tier2_interval = Duration::from_secs(600);
        c.tier2_after = Duration::from_secs(600);
        c.tier3_interval = Duration::from_secs(3600);
        c.tier3_after = Duration::from_secs(86_400);
        c.tier3_fails = 3;
        c
    }

    fn cand() -> Candidate {
        Candidate { uuid: "u".into(), name: "n".into(), url: "http://x".into() }
    }

    const NOW: i64 = 1_000_000;

    #[test]
    fn tiers_follow_changes_titles_and_failures() {
        let c = cfg();
        let mut w = Watched::new(&cand(), 1, &WatchState::default(), &c, NOW);
        assert_eq!(w.tier(&c, NOW), 1, "a new station starts in tier 1");
        assert_eq!(w.tier(&c, NOW + 600), 2, "no change for tier2_after");
        assert_eq!(w.tier(&c, NOW + 86_400), 3, "no title for tier3_after");

        w.stream_checked(Outcome { ok: true, title: true, changed: true }, &c, NOW + 86_400);
        assert_eq!(w.tier(&c, NOW + 86_400), 1, "a title brings it back");
        assert_eq!(w.next_at, NOW + 86_400 + 180);

        for i in 1..=3 {
            w.stream_checked(Outcome::default(), &c, NOW + 86_400 + i);
        }
        assert_eq!(w.tier(&c, NOW + 86_403), 3, "three failures in a row");
        assert_eq!(w.next_at, NOW + 86_403 + 3600);
        w.stream_checked(Outcome { ok: true, title: true, changed: false }, &c, NOW + 90_000);
        assert_eq!(w.fails, 0);
        assert_eq!(w.tier(&c, NOW + 90_000), 2, "back, but its title has not changed for long");
    }

    #[test]
    fn past_checks_set_the_starting_tier() {
        let c = cfg();
        let day = 86_400;
        // Played songs, the current one for 20 minutes: tier 2.
        let s = WatchState { since: Some(NOW - 1200), last_title_at: Some(NOW - 60), first_check: Some(NOW - 2 * day), checks: 500, checks_3h: 40, fails: 0 };
        assert_eq!(Watched::new(&cand(), 1, &s, &c, NOW).tier(&c, NOW), 2);
        // Checked for two days, never a title: tier 3 at once.
        let s = WatchState { since: Some(NOW - 2 * day), last_title_at: None, first_check: Some(NOW - 2 * day), checks: 300, checks_3h: 18, fails: 0 };
        assert_eq!(Watched::new(&cand(), 1, &s, &c, NOW).tier(&c, NOW), 3);
        // A few on-demand checks long ago, no title: not enough to judge.
        let s = WatchState { since: Some(NOW - 9 * day), last_title_at: None, first_check: Some(NOW - 9 * day), checks: 2, checks_3h: 0, fails: 0 };
        assert_eq!(Watched::new(&cand(), 1, &s, &c, NOW).tier(&c, NOW), 2);
        // Failing now.
        let s = WatchState { since: Some(NOW - 60), last_title_at: Some(NOW - 60), first_check: Some(NOW - day), checks: 400, checks_3h: 60, fails: 4 };
        let w = Watched::new(&cand(), 1, &s, &c, NOW);
        assert_eq!(w.tier(&c, NOW), 3);
        assert!(w.next_at >= NOW && w.next_at < NOW + 180);
    }

    #[test]
    fn second_block_only_for_stations_that_send_titles() {
        let c = cfg();
        // Never sent a title: no extra traffic, also while it is new (tier 1 or 2).
        let mut w = Watched::new(&cand(), 1, &WatchState::default(), &c, NOW);
        assert!(w.tier(&c, NOW) < 3 && !w.second_block(&c, NOW));
        // Its first title turns it on.
        w.stream_checked(Outcome { ok: true, title: true, changed: true }, &c, NOW + 10);
        assert!(w.second_block(&c, NOW + 10));
        // A title known from the database.
        let s = WatchState { since: Some(NOW - 60), last_title_at: Some(NOW - 60), first_check: Some(NOW - 86_400), checks: 400, checks_3h: 60, fails: 0 };
        let w = Watched::new(&cand(), 1, &s, &c, NOW);
        assert!(w.second_block(&c, NOW));
        // Not in tier 3 (no title for a day, or failing).
        assert!(!w.second_block(&c, NOW + 2 * 86_400));
    }

    #[test]
    fn expected_checks_follow_what_a_station_needs() {
        let c = cfg();
        // New: counted as tier 1 even while in tier 2, until checks show otherwise.
        let mut w = Watched::new(&cand(), 1, &WatchState::default(), &c, NOW);
        assert_eq!(w.expected(&c, NOW + 700), 20.0);
        // Checked 30 times in the last 3 h: 10/h.
        let s = WatchState { checks_3h: 30, ..WatchState::default() };
        assert_eq!(Watched::new(&cand(), 1, &s, &c, NOW).expected(&c, NOW), 10.0);
        // A station that stays in tier 2 converges to 6/h.
        for i in 0..60 {
            w.stream_checked(Outcome { ok: true, title: true, changed: false }, &c, NOW + 700 + i * 600);
        }
        assert!((w.expected(&c, NOW + 40_000) - 6.0).abs() < 0.1);
        // Tier 3: one an hour, whatever its rate.
        w.fails = 3;
        assert_eq!(w.expected(&c, NOW + 40_000), 1.0);
    }

    #[test]
    fn platform_stations_check_titles_by_song_and_streams_hourly() {
        let c = cfg();
        let zeno = Candidate { uuid: "z".into(), name: "Z".into(), url: "https://stream.zeno.fm/abc".into() };
        let mut w = Watched::new(&zeno, 1, &WatchState::default(), &c, NOW);
        assert_eq!(w.source, Source::Zeno("abc".into()));
        assert_eq!(w.expected(&c, NOW), 1.0, "one stream check an hour");
        w.next_at = NOW;
        w.status_at = NOW + 10;
        assert_eq!(w.due(NOW), Some(Job::Platform(Source::Zeno("abc".into()))));
        assert_eq!(w.due(NOW + 10), Some(Job::Platform(Source::Zeno("abc".into()))), "titles first");

        // A song that ends in 100 s: check again 10 s after.
        let song = crate::Outcome { ok: true, title: true, changed: true };
        w.platform_checked(Ok((song, Meta { raw: Some("A - B".into()), ends_at: Some(NOW + 100), ..Meta::default() })), &c, NOW);
        assert_eq!(w.next_at, NOW + 110);
        // Ended already (or a long one): between a minute and the tier interval.
        w.platform_checked(Ok((song, Meta { ends_at: Some(NOW - 30), ..Meta::default() })), &c, NOW);
        assert_eq!(w.next_at, NOW + 60);
        w.platform_checked(Ok((song, Meta { ends_at: Some(NOW + 900), ..Meta::default() })), &c, NOW);
        assert_eq!(w.next_at, NOW + 180);

        // The stream check records status only, and comes back in an hour.
        assert_eq!(w.due(NOW + 10), Some(Job::Stream { title: false }));
        w.stream_checked(crate::Outcome { ok: false, title: false, changed: false }, &c, NOW + 10);
        assert_eq!((w.fails, w.status_at, w.next_at), (1, NOW + 10 + 3600, NOW + 180));

        // Three platform failures: back to ICY, right away.
        for _ in 0..3 {
            w.platform_checked(Err("timeout".into()), &c, NOW + 200);
        }
        assert_eq!(w.source, Source::Icy);
        assert_eq!(w.due(NOW + 200), Some(Job::Stream { title: true }));
    }

    #[test]
    fn a_working_stream_brings_platform_titles_back_from_tier_3() {
        let c = cfg();
        let zeno = Candidate { uuid: "z".into(), name: "Z".into(), url: "https://stream.zeno.fm/abc".into() };
        // Its stream failed before: tier 3, so the platform check is an hour away.
        let s = WatchState { since: Some(NOW - 60), last_title_at: Some(NOW - 60), first_check: Some(NOW - 86_400), checks: 400, checks_3h: 18, fails: 5 };
        let mut w = Watched::new(&zeno, 1, &s, &c, NOW);
        let song = crate::Outcome { ok: true, title: true, changed: false };
        w.platform_checked(Ok((song, Meta { raw: Some("A - B".into()), ..Meta::default() })), &c, NOW);
        assert_eq!(w.next_at, NOW + 3600);
        w.stream_checked(crate::Outcome { ok: true, title: false, changed: false }, &c, NOW + 100);
        assert_eq!(w.fails, 0);
        assert_eq!(w.next_at, NOW + 100 + 180);
    }

    #[test]
    fn triton_learns_the_mount_that_answered() {
        let c = cfg();
        let t = Candidate { uuid: "t".into(), name: "T".into(), url: "https://playerservices.streamtheworld.com/api/livestream-redirect/JOY_TURKAAC.aac".into() };
        let mut w = Watched::new(&t, 1, &WatchState::default(), &c, NOW);
        let out = crate::Outcome { ok: true, title: true, changed: true };
        w.platform_checked(Ok((out, Meta { raw: Some("x".into()), mount: Some("JOY_TURK".into()), ..Meta::default() })), &c, NOW);
        assert_eq!(w.source, Source::Triton("JOY_TURK".into()));
    }

    #[test]
    fn fit_keeps_rank_order() {
        assert_eq!(fit(100.0, 50.0, &[20.0, 20.0, 20.0]), 2);
        assert_eq!(fit(100.0, 50.0, &[60.0, 1.0]), 0, "stops at the first that doesn't fit");
        assert_eq!(fit(0.0, 1e9, &[20.0, 20.0]), 2, "0 = no limit");
    }

    #[test]
    fn evictions_wait_for_a_margin_then_get_under_budget() {
        assert_eq!(evictions(100.0, 105.0, &[20.0, 20.0]), 0, "within the margin");
        assert_eq!(evictions(100.0, 130.0, &[20.0, 20.0, 20.0]), 2);
        assert_eq!(evictions(100.0, 130.0, &[1.0, 1.0]), 2, "everything, if that's what it takes");
        assert_eq!(evictions(0.0, 1e9, &[20.0]), 0, "0 = no limit");
    }
}
