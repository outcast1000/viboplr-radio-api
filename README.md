# Viboplr Radio API

A free, open service that **complements [Radio Browser](https://www.radio-browser.info)**.
Radio Browser knows *which* stations exist. This service watches *what they are doing*:

- **Now playing**, split into artist / title, with ads, IDs and station names filtered out
- **History**: what a station played, kept for 7 days
- **Status**: online/offline, HTTP status, time to first byte, uptime over 24 h and 7 days
- **Stream details**: what the stream reports about itself (`icy-name`, genre, description, bitrate, server)

Stations are identified by their Radio Browser **`stationuuid`**, so any Radio Browser client can
use this data without mapping anything.

Live at **https://radio.viboplr.com**. A single Rust binary (~9 MB, ~20 MB RAM) with SQLite.

## What is monitored

- Radio Browser's **1,000 most clicked** stations are candidates. They are monitored from the
  top down while the stream checks they need fit in a budget of **6,500 checks an hour** (about
  650–700 stations). **Tier 1** (title changed recently) every **180 s**. **Tier 2** (no change for
  **10 min**) every **600 s**. **Tier 3** (no title for **24 h**, e.g. HLS streams, or **3**
  failed checks in a row) every **hour**, status only; a title brings a station back to tier 1.
  `tier` in responses is 1, 2 or 3.
- Stations on **Zeno.fm** and **Triton (StreamTheWorld)** get their titles from the platform's
  own metadata service, a few hundred bytes instead of a piece of the stream; Triton's are
  checked again right after the current song ends. Their stream is checked hourly for status.
  `title_source` in `/json/stations/{uuid}` is `icy`, `zeno` or `triton`. Triton also sends the
  album and cover art: `album` and `art_url` in `now` and history objects (`null` when unknown;
  any station playing the same song gets them).
- **The same stream listed more than once** (another name, `http` vs `https`, a tracking
  parameter, Shoutcast's `/` vs `/;`) is checked once: the entry that sends titles, else the best
  ranked, with the rank of the best listed entry. The other entries answer with its now playing,
  history and status, monitored like it; `same_stream_as` in `/json/stations/{uuid}` gives the
  uuid whose checks answer (`null` otherwise). Search and `/json/onair` list the stream once.
- **Listener counts** come hourly from the status pages of Icecast and Shoutcast v2 servers that
  publish one (`listeners` in `/json/stations/{uuid}`, `null` otherwise).
- **Any other station** is checked when someone asks for it. The answer is cached for **180 s**.
  These stations get now playing and status, but no history.

All of these numbers are configurable (see [`.env.example`](.env.example)).

## API

JSON, no key, no account. Please send a descriptive `User-Agent`. Times are ISO 8601 UTC.

| Method | Path | What |
|---|---|---|
| GET | `/json/stations/{uuid}` | Station, now playing, stream details, status |
| GET | `/json/stations/{uuid}/now` | Now playing only |
| GET | `/json/stations/{uuid}/history?limit=50&before=…&all=true` | Recently played, newest first. `all=true` also includes non-songs |
| GET | `/json/stations/{uuid}/status` | Online, uptime, last 20 checks |
| GET | `/json/now?uuids=a,b,c` | Now playing for up to 100 stations. Cached data only, never starts a check |
| GET | `/json/onair` | Every song the monitored stations are playing now, newest first, with each station's name, logo, stream and tags |
| GET | `/json/search/now?artist=…&title=…&q=…` | Stations playing a matching song now |
| GET | `/json/search/plays?artist=…&title=…&q=…&since=…&before=…` | Matching songs from history, newest first |
| GET | `/json/search/stations?artist=…&title=…&q=…` | Stations playing a matching song now or this week, one per station |
| GET | `/json/classify?title=…&uuid=…&name=…` | Is a stream title a song? For players that read titles from the stream |
| GET | `/json/stats` | Service statistics: monitoring, bandwidth, CPU and memory |
| GET | `/health` | `ok` |

The `now_source` / `source` field says where an answer came from:

| Value | Meaning |
|---|---|
| `monitor` | A monitored station, from its latest scheduled check |
| `cache` | An unmonitored station, checked less than 180 s ago |
| `live` | An unmonitored station, checked for this request |
| `stale` | The live check budget is used up; this is the last known result |
| `unavailable` | Same, and there is no earlier result |

```json
GET /json/stations/b1201e74-2979-44d8-866e-02f74347a8d0/now
{"stationuuid":"b1201e74-…","name":"Radio Armisa","monitored":true,"source":"monitor",
 "now":{"raw":"Indeep - Last Night a D.J. Saved My Life","artist":"Indeep",
        "title":"Last Night a D.J. Saved My Life","is_song":true,
        "since":"2026-12-23T20:21:54Z","checked_at":"2026-12-23T20:22:25Z"}}
```

### Search

Find stations by what they are playing, or have played:

- `artist` and `title` search those fields, and `q` searches both. Give at least one of them.
  Every word must match. Case and accents are ignored, and the last word may be the start of a word:
  `title=propa` finds "Propane Nightmares".
- `/json/search/now` covers monitored stations, plus other stations someone asked about
  recently. A title counts as "now" if it was seen within `seen_within_s` (two tier 2
  intervals, 20 min). It never starts a check.
- `/json/search/plays` searches the history of monitored stations (7 days). Page back with
  `before`, and limit the period with `since` (ISO 8601 or unix seconds).
- `/json/search/stations` answers both at once, one row per station: the ones playing a match
  now first (`on_air: true`, newest song first), then the ones that played one, latest first.
  Each has `plays` (its matching plays in history), `last_played` (the latest of them) and `now`
  (what it plays now, any song seen within `seen_within_s`, matching or not). History is read
  up to 5,000 matching plays, newest first; `plays_complete: false` says the cap was reached
  and older plays went uncounted.
- Songs only by default; `all=true` includes non-songs. `limit` is 50 by default and 100 at most.
- Every result includes the station's `stationuuid` and `name`.

```json
GET /json/search/now?artist=olivia%20dean
{"seen_within_s":1200,"stations":[{"stationuuid":"960c37c6-…","name":"Cadena 100","monitored":true,
 "now":{"raw":"Olivia Dean - So easy (to fall in love)","artist":"Olivia Dean","title":"So easy (to fall in love)",
        "is_song":true,"since":"2026-12-24T01:03:41Z","checked_at":"2026-12-24T01:04:21Z"}}]}
```

```json
GET /json/search/stations?q=daft%20punk
{"seen_within_s":1200,"history_days":7,"plays_complete":true,"stations":[
 {"stationuuid":"…","name":"Cadena 100","monitored":true,"on_air":true,"plays":3,
  "last_played":{"raw":"Daft Punk - Da Funk","artist":"Daft Punk","title":"Da Funk","is_song":true,"started_at":"2026-12-24T22:10:05Z"},
  "now":{"raw":"Daft Punk - One More Time","artist":"Daft Punk","title":"One More Time","is_song":true,
         "since":"2026-12-25T09:01:12Z","checked_at":"2026-12-25T09:02:40Z"}},
 {"stationuuid":"…","name":"Three FM","monitored":true,"on_air":false,"plays":2,
  "last_played":{"raw":"Daft Punk - Aerodynamic","artist":"Daft Punk","title":"Aerodynamic","is_song":true,"started_at":"2026-12-25T08:20:00Z"},
  "now":{"raw":"Abba - SOS","artist":"Abba","title":"SOS","is_song":true,"since":"2026-12-25T08:58:00Z","checked_at":"2026-12-25T09:02:10Z"}}]}
```

### Is it a song?

A player reads the stream's own title, a few minutes ahead of this service's checks. To know
whether that title is a song, it can ask:

```json
GET /json/classify?uuid=b1201e74-2979-44d8-866e-02f74347a8d0&title=Radio%20Armisa%20-%20Best%20Hits
{"stationuuid":"b1201e74-…","raw":"Radio Armisa - Best Hits","is_song":false,
 "artist":null,"title":"Radio Armisa - Best Hits","reason":"station name"}
```

The title goes through the same rules as the titles this service stores, with the station's
names (what this service knows of the `uuid`, plus `name` if given) and the operator's
blocklist. On top of them, **a title a monitored station sent more than 3 times in the last
hour is not a song** (`reason` `repeated`; both numbers are settings): a show's name, an ad or
a jingle that comes back between songs. The same title back after a moment without one is the
same play, not another. The rule applies to stored titles too, earlier plays in the hour
included; a non-song has `artist` `null` and `title` the raw text. Repeats are matched on the
exact title, so for Zeno.fm and Triton stations, whose stored titles come from the platform,
the title a player reads from the stream may not match.
`uuid` and `name` are optional; without them only the generic rules apply. The stream is
never checked, so the answer is quick and costs no live check.

### Limits

Per IP (IPv6 per /64):
- 60 requests a minute.
- 5 live checks of unmonitored stations a minute.
- Across the whole service: 30 live checks a minute.

Over the limit you get `429` with `Retry-After`. After 10 rejected requests within 5 minutes,
the IP is blocked for 15 minutes.

## Running it

```bash
cargo run --release                       # http://localhost:8080, data in ./data
docker compose up -d                      # behind Nginx Proxy Manager, see docs/DEPLOY.md
```

## Docs

- [docs/DESIGN.md](docs/DESIGN.md): measurements, decisions, how a check works, roadmap
- [docs/DEPLOY.md](docs/DEPLOY.md): VPS with Nginx Proxy Manager and Cloudflare

Data about stations comes from [Radio Browser](https://www.radio-browser.info). Thank you to its community.

## License

MIT
