# Design and feasibility

## 1. What we measured (2026-12-23)

Radio Browser has **70,580 stations** (`/json/stats`). We probed the 60 most clicked ones
(`tools/probe.mjs`): we connected with `Icy-MetaData: 1`, read up to the first metadata block,
then disconnected.

| Result | Count |
|---|---|
| ICY metadata offered (`icy-metaint`) | 50 (83%) |
| …with a non-empty `StreamTitle` | 41 (68% of all) |
| HLS (`.m3u8`), no ICY | 5 |
| Plain HTTP, no metadata | 3 |
| Error / timeout | 2 |

- One ICY sample costs **~18 KB** and takes **~0.5–7 s** (avg 4.4 s). Most of that is waiting
  for the first `metaint` bytes of audio.
- Some titles are not songs: the station's name ("Europe 1 - La radio libre"), ads, IDs
  ("711736 - 711736"), or a URL. We need a filter (§4.3).

**Conclusion:** now playing works for about 2/3 of popular stations with one generic method.
The limit is bandwidth, not CPU, so **we can't watch all 70k stations all the time. We don't need to.**

## 2. Decisions (v0.1)

| Topic | Decision |
|---|---|
| Language | **Rust** (tokio, axum, reqwest/rustls, rusqlite). ~9 MB binary, ~20 MB RAM |
| Monitored set | Radio Browser **top 1,000** by clicks (refreshed daily) are candidates, monitored in rank order within a **budget of 6,500 checks/h** (§3.1). Was a fixed top 500 until 2026-12-25 |
| Frequency | **Tier 1: 180 s.** A station drops to **tier 2: 600 s** when its info has not changed for 600 s, and returns to tier 1 on the next change. **Tier 3: 3600 s**, status only, after 24 h without a title or 3 failed checks in a row. All configurable |
| Other stations | **Checked on demand**, result cached **180 s**. No history |
| Abuse protection | Cloudflare in front, plus per-IP limits and temporary bans in the app |
| Hosting | Docker container behind Nginx Proxy Manager, image built by GitHub Actions to GHCR |

## 3. Budget

| | Checks/s | Bandwidth | Per month |
|---|---|---|---|
| All 500 in tier 1 (worst case) | 2.8 | ~0.4 Mbit/s | ~130 GB |
| Expected mix (~60% tier 1) | ~2 | ~0.3 Mbit/s | ~95 GB |
| On-demand, at the global cap of 30/min | 0.5 | ~0.07 Mbit/s | ≤ 23 GB |

Talk stations quickly settle in tier 2. Stations without titles and offline ones go to tier 3
(§3.1).

**Measured (2026-12-24, #3, #4):** a check costs far more on the wire than it reads. On the
VPS, the 100 most-clicked stations averaged **~47 KB received per check against ~15 KB read**.
Stream servers send a burst of audio on connect, and about a TCP window's worth more is in
flight when we close. A **4 KB `SO_RCVBUF`** cut that to **~20 KB per check (−58%)**, with the
same success rate and titles and a slightly slower p90 (+0.6 s). The full results are in
[`tools/rcvbuf-spike`](../tools/rcvbuf-spike/README.md).

That puts the table above too low by about 2.5×. As a rough extrapolation, ~2 checks/s at 47 KB
is **~240 GB/month** today, and about **~105 GB/month** with a 4 KB buffer. `/json/stats`
`bandwidth.network` shows the real figure. Stream checks now use their own HTTP client
(`src/stream.rs`) with a 4 KB buffer, `RADIO_STREAM_RECV_BUFFER` (#5). Production before that
change: 57.9 KB received per check against 15.9 KB read, over all 500 monitored stations.

**Missed songs:** checks every 180 s miss songs shorter than about 3 min that fall between two
checks. That's roughly 10–20% of songs on music stations. Lowering `RADIO_TIER1_INTERVAL_S`
to 120 cuts this to ~5% for ~50% more traffic.

### 3.1 Check budget and tier 3 (2026-12-25)

On 2026-12-24, 163 of the 500 monitored stations could never give a title: 65 HLS, 15 without
ICY metadata, 74 sending ICY metadata with an always empty `StreamTitle`, and 9 dead or failing
most checks. They used ~16% of all checks (~1,050/h). Many are among the most popular stations
(France Inter, BBC Radio 4, NPR, RTL), so they stay monitored, but in **tier 3**: one check an
hour for status, back to tier 1 on the first title.

The monitored set is now sized by a budget, not a count. Each station has an expected check
rate: tier 3 costs 1/h; otherwise a moving average of its tier per check (tier 1 = 20/h,
tier 2 = 6/h), seeded from its checks in the last 3 hours, or 20/h when it has none. Every 60 s
`rebalance` adds the next candidates in rank order while the total fits in
`CHECK_BUDGET_PER_H`, and drops the lowest ranked only when the total is 10% over, so tier
changes don't churn the set. A station's state (last title, last change, failures, rate) is
rebuilt from the database when it is admitted, so restarts keep tiers.

Simulated on a copy of the production database: the same 6,500 checks/h monitor **~540–600
stations** instead of 500, ~160 of them in tier 3; **~690** with platform metadata (§4.3.1). The budget counts checks, not bytes; a tier 3
check of an HLS or no-ICY stream stops after the headers.

### On demand (stations outside the monitored set)

1. **Validation:** the uuid's format is checked. A uuid Radio Browser doesn't know is remembered for 1 h.
2. **Cache:** a result less than `ONDEMAND_CACHE_S` old is served as is.
3. **Single flight:** concurrent requests for the same station share one check.
4. **Budget:** a check needs a token from the IP (`ONDEMAND_PER_IP_PER_MIN`) and from the
   service (`ONDEMAND_GLOBAL_PER_MIN`). Without one, the last known result is returned
   (`source: stale`), or `503` + `Retry-After` when there is none.
5. **Station lookup:** the station's details come from Radio Browser `byuuid`, kept for 24 h.
6. **Batches:** `/json/now?uuids=` never starts checks.

The API only ever takes a uuid, never a URL. Stream URLs come from Radio Browser and are
checked against private, loopback and link-local ranges, both at DNS resolution and on every
redirect. So nobody can use the service to reach internal addresses (SSRF).

### Abuse protection

1. **Cloudflare:** caching (`Cache-Control: max-age=30/60` on responses) and one rate-limit rule.
2. **App:** a token bucket per client IP. That's `CF-Connecting-IP` when NPM's `X-Real-IP`
   is a Cloudflare address, otherwise `X-Real-IP` itself, so the header can't be forged.
   - 60 requests a minute.
   - After 10 rejections within 5 minutes, the IP is blocked for 15 minutes.
   - IPv6 clients are grouped per /64.
   - Memory is bounded at 200k tracked clients; idle ones are dropped after 10 minutes.

## 4. How a check works

### 4.1 ICY sample (default)
`GET url_resolved` with `Icy-MetaData: 1`, a 10 s timeout and a 64 KB read limit. Read headers
(`icy-name`, `icy-genre`, `icy-description`, `icy-url`, `icy-br`, `icy-sr`, `content-type`,
`server`), skip `metaint` bytes, parse `StreamTitle='…';`, disconnect.
`.pls`/`.m3u` were already resolved by Radio Browser (`url_resolved`); we follow up to 5 redirects.
The connection uses a small TCP receive buffer (4 KB, set before connecting), which limits the
burst a server can send before we close (§3). `ICY 200 OK` (Shoutcast v1) and chunked bodies are
accepted.

### 4.2 Server status pages: listener counts (2026-12-25)
Measured on Radio Browser's top 1,000 (`tools/platforms.mjs`): Icecast `/status-json.xsl` lists
our mount for 107 stations, Shoutcast v2 `/stats?json=1` for 77. The `server` header doesn't
predict support (proxies hide it), so each server is asked. Not used for titles: Icecast pages
are large (median 10 KB, p90 79 KB, max 244 KB, against ~20 KB for an ICY check, unless many of
our stations share a server, which is rare: 13 of 80), often mis-encoded (UTF-8 read as
Latin-1), and Shoutcast's single-stream fallback sometimes picks another stream. They do give
**listener counts** (current and peak), so `listeners.rs` reads them hourly, one request per
server, and asks a server without a page again after a day. First run on the simulated set:
98 stations from 97 servers, 3.7 MB including the discovery of ~600 servers.

### 4.3 Cleaning titles
- Split `Artist - Title` on the first ` - `. Keep the raw string as well.
- Treat it as **not a song** when it equals or contains the station name or `icy-name`, has
  no ` - `, is a URL, is all digits, or appears on a small blocklist (ads, "Unknown").
  Non-songs update `now` (shown as text) but are not added to history as tracks.
- Ignore repeats: a new history row only when the cleaned title changes.
- Other layouts some stations send (#6; checked against the live titles of the top 1,000,
  where only these changed): `Title by Artist - … on walmradio.com` (split on the last ` by `,
  only when a `… on <web address>` part follows, and not after credits like "Hosted by"); RadioMediaset's 9-field
  `ARTIST~TITLE~ALBUM~YEAR~?~DURATION~START~START~STATION`; form-encoded titles (`+` for
  spaces, no whitespace), where an artist sent twice in a row is kept once. Virgin Radio
  Classic Rock's 11-field `~` layout puts the title first and is left as a non-song.
- WALM 2 HD's `Work - Movement by Performer | WALM2 - walmradio.com` (#9): a ` | ` part that
  is one word starting the address's host or the station's name, just before the address, is
  promotion. After it is removed, the last ` by ` (when it follows the last separator) splits
  off the performer, and everything before it, dashes included, is the title.
- **The station first (#10, #12; 2026-12-30):** a title whose first part is the station is not a
  song. Names are compared with whitespace and case ignored (`MagicFM` is `Magic FM`); a first
  part that is the name and more counts for names of two or more words (`MagicFM Live!`), and
  the start of the name counts when it has two or more words and contains "radio" or "FM"
  (`Virgin Radio` on Virgin Radio Italy; `Kumar Sanu` on Kumar Sanu Radio stays an artist).
  What follows is not split into a song even when it reads `X - Y`: in the live titles of the
  top 1,000 it was as often a show (`SKYROCK - Difool - Le Morning`) or a layout in another
  order (`MY RADIO DJ - Title - Film - Singers`) as Magic FM's `Artist - Title`, so Magic FM's
  songs are left out of history rather than stored under the wrong artist. Telling the two
  apart would need a per-station signal (does the station put its name before nearly every
  title?), not done.
- **Repetition (2026-12-29):** a title a monitored station sent more than `REPEAT_MAX` (3)
  times within `REPEAT_WINDOW_S` (1 h) is not a song, whatever its shape: show names, ads and
  jingles typed as "Artist - Title" come back between songs, songs don't (a hot rotation is
  well under 4 plays an hour). The fourth sighting is stored as a non-song and the earlier plays
  in the window are marked too (artist none, title the raw text, `plays_fts` updated by hand). The
  same title back after a blank (radiojar's empty blocks, stale platform data) is the same play,
  so a long mix isn't counted once per dropout. Only history counts, so unmonitored stations never trip it, and a
  jingle shorter than the check interval is mostly missed. `/json/classify` gives players the
  same verdict for the title they read from the stream.
- An empty first ICY metadata block (radiojar sends them at random) is followed by one more
  block, when it fits in `MAX_READ_BYTES` and before the timeout. It costs up to one more
  `icy-metaint` of audio, so only title checks of stations that send titles do it: monitored
  ones that have had a title and are not in tier 3, and on-demand ones whose last check had a
  title. Status-only checks never do.

### 4.3.1 Platform metadata: Zeno.fm and Triton (2026-12-25)
Same measurement. For stations on these platforms the title comes from the platform's metadata
service, and the stream is checked only hourly for status (`platforms.rs`):

| Platform | Stations in top 1,000 | Answered | Agrees with ICY | Response |
|---|---|---|---|---|
| Zeno.fm (`api.zeno.fm/mounts/metadata/subscribe/{mount}`, first event) | 89 | 82 | 80 of 80 | ~130 B |
| Triton (`np.tritondigital.com/public/nowplaying`) | 60 | 44 | 31 of 37 | ~1–5 KB |
| Radio.co (`public.radio.co/stations/{id}/status`) | 4 | 3 | 3 of 3 | ~2 KB, not used (too few) |
| AzuraCast (`/api/nowplaying`) | 14 | 13 | 9 of 13 | ~21 KB per server, not used |

Triton's disagreements are timing (its data runs ahead of the stream), and 7 of its stations
had a title where ICY had none. Triton reports each track's start and duration, so the next
check is 10 s after the song should end (at least 60 s, at most the tier interval): short
songs are no longer missed. A track that ended over 2 minutes ago means an ad break or talk:
no title.

**Album and cover art (#7).** Triton tracks carry `track_album_name` and `track_cover_url`.
They go into `track_art`, keyed by the cleaned artist and title (case-insensitive for ASCII),
so any station playing the same song shows them, ICY ones included. Only http(s) URLs, never
fetched; an "album" without letters (programme segments send IDs and timestamps) is dropped.
`now` and history objects carry `album` and `art_url`. Rows go when no play in history can
refer to them (`HISTORY_DAYS`).

**History is not backfilled (#7).** Triton also returns the last N tracks. Measured after the
deploy (2026-12-25): Triton stations recorded 95 of their last 97 tracks, and both misses came
from a scheduling bug, since fixed: a platform station whose stream recovered stayed on tier 3's
hourly title checks. Backfilling would insert plays out of time order, which history search
relies on (§7), for almost no gain.

On the simulated set, platforms take 104 stations (56 Zeno, 48 Triton) off stream checks, so
the same budget monitors ~690 stations instead of ~600. Platform responses averaged ~340 B.

### 4.4 HLS (later)
HLS streams carry titles as ID3 tags in segments or in `#EXTINF` attributes. That needs
segment parsing. **Not in v1**, but these stations still get status and stream details.

### 4.5 Status
Every check records: ok / http error / timeout / not audio, HTTP status, time to first byte.
Uptime % is computed from those rows. They're kept `RADIO_CHECKS_DAYS` (7) days.

## 5. Images

- **Station logo**: Radio Browser's `favicon` is often missing or broken. Check it once
  a day (HEAD, image content type, size). If it's bad, try the homepage's
  `apple-touch-icon` / `og:image`. We store the **URL** and its size, never the image itself.
- **Cover art per song**: look up `artist + title` once, cache it forever (even misses,
  so we don't ask again). Free sources without a key: **iTunes Search API**
  (~20 req/min, so queue it) and **Deezer** search, with MusicBrainz + Cover Art Archive
  as a fallback. Only for songs heard on 2+ checks, to skip ads.

## 6. Schedule (the hard part)

There is **no standard** for radio schedules. Options, from cheapest:

1. **Inferred** (v2): rows in history that aren't songs ("Morning Show with X") and
   repeat at the same weekday/hour become "probable shows". This is free, but rough.
2. **Community submitted** (v2): a station or listener submits a simple weekly JSON
   (`[{day, start, end, title}]`), reviewed through a GitHub PR into `schedules/`. That
   is transparent and costs nothing to host.
3. **Adapters** (v3): small per-network scrapers for big broadcasters with public schedule
   APIs/pages (BBC, ARD, Radio France…). Valuable, but each one needs upkeep.

v1 ships without a schedule. The field exists in the API as `null`.

## 7. Architecture

One Rust process (tokio + axum + reqwest/rustls + rusqlite/bundled SQLite):

```
              ┌──────────── node process ─────────────┐
Radio Browser │ rb-sync (daily)  ──► stations table   │
 (daily sync) │ scheduler ─► checker pool (N=32)      │──► SQLite (WAL) ./data/radio.sqlite
              │            └► coverart queue (slow)   │
Clients ─────►│ HTTP API (axum, rate limit, cache hdrs)│
              └───────────────────────────────────────┘
          Cloudflare ─► Nginx Proxy Manager ─► container
```

### Tables
- `stations(uuid PK, name, url, homepage, favicon, countrycode, codec, bitrate, tags, top_rank, fetched_at)`. `top_rank` is set for monitored stations
- `stream_info(uuid PK, json, updated_at)`: what the stream reports about itself
- `now(uuid PK, raw, artist, title, is_song, since, checked_at)`
- `plays(uuid, started_at, raw, artist, title, is_song)`: monitored stations only, kept `HISTORY_DAYS`
- `checks(uuid, at, ok, http_status, ttfb_ms, error)`: kept `CHECKS_DAYS`
- `plays_fts`, `now_fts`: FTS5 indexes over artist and title (`unicode61`, accents removed),
  kept in sync by triggers. History search orders by `plays.id`, which follows time, so a
  common word stops after `limit` matches: ~15–40 ms on 2M synthetic plays, against
  200–400 ms when sorting by `started_at`

Storage at 500 stations, measured on 2026-12-24 from the live database: ~3,350 plays/h at ~207 B
(plus ~55–80 B of search index) and ~6,800 checks/h at ~126 B. History was cut from 14 to 7 days
to keep the database small: ~560k plays (~150 MB with the index) and ~1.15M checks (~145 MB) make
**~300–350 MB** at full retention, reached after 7 days. With 14 days it would be ~450–550 MB.

### Being a good citizen
- `User-Agent: ViboplrRadioAPI/<version> (+https://radio.viboplr.com)`
- At most 1 connection per stream host at a time. Global concurrency limit. Back off on errors.
- Honour a per-host opt-out list. A station owner can ask to be excluded.
- Use Radio Browser's dataset under its terms and credit it. Don't send it clicks
  (we aren't listeners).

## 8. Optional: listeners contribute titles (v2)

Clients that already play a station see its `StreamTitle` locally (the Vibo plugin does,
through `api.playback.onStreamTitle`). An opt-in `POST /json/stations/{uuid}/seen
{title}` would cover stations we don't watch, and HLS streams, at zero bandwidth. It needs
abuse protection: rate limits per IP, and only accepting titles that a server check
confirms or that several clients report. This should not be in the MVP.

## Roadmap

**v0.1 (done)**
- Radio Browser top 500 sync, ICY checker, title cleaning, tier 1 / tier 2 scheduling
- ~~Check budget and tier 3~~ done (2026-12-25): top 1,000 candidates within 6,500 checks/h
- On-demand checks with cache, single flight and budgets. SSRF protection
- `stations/{uuid}`, `now`, `history`, `status`, batch `now`, `stats`
- Per-IP rate limits and temporary bans, retention, Docker image, CI

**v0.2**
- ~~Icecast/Shoutcast status endpoints~~ done (2026-12-25) for listener counts (§4.2)
- ~~Platform metadata~~ done (2026-12-25): Zeno.fm and Triton titles, song-end scheduling (§4.3.1)
- ~~Triton album and cover art~~ done (#7); Triton history backfill not needed (§4.3.1)
- Station logo check, cover art lookups
- ~~`tracks/search`~~ done: `/json/search/now` and `/json/search/plays` (FTS5, #2), and
  `/json/search/stations` (both per station, with match counts and what each plays now)
- The Vibo Live Radio plugin uses the API for "Songs heard" and status
- ~~Shoutcast v1 (`ICY 200 OK` status line) support~~ done with #5
- ~~Small TCP receive buffer for stream checks~~ done (#5): about −58% stream traffic in the spike
- ~~Read a second metadata block when the first is empty~~ done (#6): radiojar sends empty ones at random

**v0.3+**
- HLS metadata, inferred and community schedules, contributed titles, public daily dumps
