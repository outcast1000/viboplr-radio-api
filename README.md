# Viboplr Radio API

A free, open service that **complements [Radio Browser](https://www.radio-browser.info)**.
Radio Browser knows *which* stations exist. This service watches *what they are doing*:

- **Now playing**, split into artist / title, with ads, IDs and station names filtered out
- **History**: what a station played, kept for 14 days
- **Status**: online/offline, HTTP status, time to first byte, uptime over 24 h and 7 days
- **Stream details**: what the stream reports about itself (`icy-name`, genre, description, bitrate, server)

Stations are identified by their Radio Browser **`stationuuid`**, so any Radio Browser client can
use this data without mapping anything.

Hosted at **https://radio.viboplr.com**. A single Rust binary (~9 MB, ~20 MB RAM) with SQLite.

## What is monitored

- The **500 most clicked** Radio Browser stations are checked continuously. **Tier 1** (title
  changed recently) every **180 s**. **Tier 2** (no change for **10 min**) every **600 s**.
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
| GET | `/json/stats` | Service statistics |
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
