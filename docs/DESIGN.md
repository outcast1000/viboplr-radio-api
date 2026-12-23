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

## 2. Budget

Songs last ~3–4 min, so a check every 60–120 s catches nearly every song.

| Stations watched | Interval | Checks/s | Bandwidth | Per month |
|---|---|---|---|---|
| 500 | 90 s | 5.6 | ~0.8 Mbit/s | ~270 GB |
| 2,000 | 90 s | 22 | ~3.2 Mbit/s | ~1.1 TB |
| 5,000 | 120 s | 42 | ~6 Mbit/s | ~2 TB |

A typical VPS includes 1–20 TB a month, so **2,000 stations watched at once** is a
comfortable target for v1. Two techniques make this cheaper:

1. **Server status endpoints** (§4.2): an Icecast `status-json.xsl` returns the titles of
   *every* mount on a server in ~1–5 KB, so many stations cost one request. Shoutcast has
   `/stats?json=1` (v2) and `/7.html` (v1).
2. **Adaptive interval**: after a title change, check again sooner. When the title has stayed
   the same for a long time (talk radio, a station that only shows its name), check less often,
   up to every 10 min.

## 3. What we watch (the simple part)

Three sources decide which stations are watched:

1. **On demand**: any API request for a station watches it for 48 h after the last request.
   Clients like the Vibo Live Radio plugin keep the stations people actually listen to warm.
2. **Popular**: Radio Browser's top N by `clickcount` (e.g. 500), refreshed daily.
3. **Pinned**: a small list in the config.

Above the limit, on-demand stations are dropped by least recent request. A station that has
been offline for 24 h moves to an hourly status check only.

The whole Radio Browser station list is synced once a day (`/json/stations`, ~40 MB, or
incrementally via `/json/stations/changed`). That gives us `url_resolved`, name, favicon and
homepage for every uuid without asking per station.

## 4. How a check works

### 4.1 ICY sample (default)
`GET url_resolved` with `Icy-MetaData: 1`, a 10 s timeout and a 64 KB read limit. Read headers
(`icy-name`, `icy-genre`, `icy-description`, `icy-url`, `icy-br`, `icy-sr`, `content-type`,
`server`), skip `metaint` bytes, parse `StreamTitle='…';`, disconnect.
`.pls`/`.m3u` were already resolved by Radio Browser (`url_resolved`); we follow up to 5 redirects.

### 4.2 Server status (cheaper, detected automatically)
When the `server` header says `Icecast 2.x`, try `{origin}/status-json.xsl` once. If it works
and lists our mount, check that station through it from then on, grouped by host (one request
per host per cycle). Same for Shoutcast v2 `/stats?sid=…&json=1`. Fall back to 4.1 on failure.

### 4.3 Cleaning titles
- Split `Artist - Title` on the first ` - `. Keep the raw string as well.
- Treat it as **not a song** when it equals or contains the station name or `icy-name`, has
  no ` - `, is a URL, is all digits, or appears on a small blocklist (ads, "Unknown").
  Non-songs update `now` (shown as text) but are not added to history as tracks.
- Ignore repeats: a new history row only when the cleaned title changes.

### 4.4 HLS (later)
HLS streams carry titles as ID3 tags in segments or in `#EXTINF` attributes. That needs
segment parsing. **Not in v1**, but these stations still get status and stream details.

### 4.5 Status
Every check records: ok / http error / timeout / no audio, HTTP status, time to first byte.
Uptime % is computed from those rows. Rows older than 7 days are rolled up hourly.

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

One Node.js process (Node ≥ 24; built-in `node:sqlite`, `fetch`; no native dependencies):

```
              ┌──────────── node process ─────────────┐
Radio Browser │ rb-sync (daily)  ──► stations table   │
 (daily sync) │ scheduler ─► checker pool (N=64)      │──► SQLite (WAL) ./data/radio.sqlite
              │            └► coverart queue (slow)   │
Clients ─────►│ HTTP API (node:http, ETag, cache hdrs)│
              └───────────────────────────────────────┘
          Caddy / Cloudflare in front (TLS, caching of /now for 15 s)
```

### Tables (sketch)
- `stations(uuid PK, name, url, homepage, favicon, logo_url, codec, bitrate, server_kind, status_url, icy_* , updated_at)`
- `watch(uuid PK, reason, last_requested_at, next_check_at, interval_s, fail_count)`
- `now(uuid PK, raw, artist, title, is_song, since, checked_at)`
- `tracks(id PK, artist_norm, title_norm, artist, title, cover_url, cover_checked_at)` unique on the normalized pair
- `plays(uuid, started_at, track_id NULL, raw)` index on (uuid, started_at DESC); kept 14 days
- `checks(uuid, at, ok, http, ttfb_ms, err)` kept 7 days, then rolled up into `uptime_hourly`

Storage estimate: 2,000 stations × ~15 plays/h × 24 h × 14 days ≈ 10M play rows ≈ ~1 GB.
That's fine for SQLite. Retention is configurable.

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

**v0.1 MVP (aim: a weekend or two)**
- RB daily sync, watch set (on demand + top 500), ICY checker, title cleaning
- `now`, `history`, `status`, `stations/{uuid}`, batch `now`, `stats`
- SQLite + retention jobs, systemd + Caddy deploy, a minimal landing page with docs

**v0.2**
- Icecast/Shoutcast status endpoints, adaptive intervals
- Station logo check, cover art queue
- `tracks/search`, Vibo Live Radio plugin uses the API for "Songs heard" and status

**v0.3+**
- HLS metadata, inferred + community schedules, contributed titles, public daily dumps
