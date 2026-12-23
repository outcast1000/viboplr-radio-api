//! Checks the monitored (top N) stations. Tier 1 every `tier1_interval`;
//! a station whose info has not changed for `tier2_after` drops to tier 2
//! (every `tier2_interval`) until it changes again.

use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::{now_ts, AppState};

#[derive(Debug, Clone)]
pub struct Watched {
    pub name: String,
    pub url: String,
    pub next_at: i64,
    pub last_change_at: i64,
    pub running: bool,
}

impl Watched {
    pub fn tier(&self, st: &AppState, now: i64) -> u8 {
        if now - self.last_change_at >= st.cfg.tier2_after.as_secs() as i64 { 2 } else { 1 }
    }
}

/// Loads the top list from Radio Browser (or from the database when it is
/// fresh enough or Radio Browser is unreachable) and updates the watch map.
pub async fn refresh_top(st: &Arc<AppState>, force: bool) {
    let now = now_ts();
    let stored = st.db.top_stations().await.unwrap_or_default();
    let fresh = stored.first().is_some_and(|s| now - s.fetched_at < st.cfg.top_refresh.as_secs() as i64);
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

    let t1 = st.cfg.tier1_interval.as_secs() as i64;
    let mut w = st.watched.write().await;
    let mut next: HashMap<String, Watched> = HashMap::with_capacity(stations.len());
    for s in stations {
        let entry = match w.remove(&s.uuid) {
            Some(mut old) => {
                old.name = s.name;
                old.url = s.url;
                old
            }
            // Spread the first checks over one tier 1 interval.
            None => Watched { name: s.name, url: s.url, next_at: now + fastrand::i64(0..t1.max(1)), last_change_at: now, running: false },
        };
        next.insert(s.uuid, entry);
    }
    *w = next;
    tracing::info!("monitoring {} stations", w.len());
}

pub async fn run(st: Arc<AppState>) {
    let sem = Arc::new(Semaphore::new(st.cfg.check_concurrency.max(1)));
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        let now = now_ts();
        let due: Vec<(String, String, String)> = {
            let w = st.watched.read().await;
            let mut due: Vec<_> = w.iter().filter(|(_, x)| !x.running && x.next_at <= now).map(|(u, x)| (x.next_at, u.clone(), x.name.clone(), x.url.clone())).collect();
            due.sort();
            due.into_iter().map(|(_, u, n, url)| (u, n, url)).collect()
        };
        for (uuid, name, url) in due {
            let Ok(permit) = sem.clone().try_acquire_owned() else { break };
            if let Some(x) = st.watched.write().await.get_mut(&uuid) {
                x.running = true;
            }
            let st = st.clone();
            tokio::spawn(async move {
                let changed = crate::check_station(&st, &uuid, &name, &url, true).await;
                let now = now_ts();
                if let Some(x) = st.watched.write().await.get_mut(&uuid) {
                    if changed {
                        x.last_change_at = now;
                    }
                    let interval = if x.tier(&st, now) == 1 { st.cfg.tier1_interval } else { st.cfg.tier2_interval };
                    x.next_at = now + interval.as_secs() as i64;
                    x.running = false;
                }
                st.stats.scheduled_checks.fetch_add(1, Ordering::Relaxed);
                drop(permit);
            });
        }
    }
}
