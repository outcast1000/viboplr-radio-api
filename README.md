# Viboplr Radio API

A free, open, community service that **complements [Radio Browser](https://www.radio-browser.info)**.
Radio Browser knows *which* stations exist. This service watches *what they are doing*:

- **Now playing + history**: the songs a station played, kept for a limited time (default 14 days)
- **Status**: online/offline, last check, response time, uptime over 24h / 7d
- **Stream details**: what the stream itself reports (`icy-name`, genre, description,
  bitrate, codec, sample rate, server software)
- **Images**: a checked station logo, plus cover art for the songs it plays
- **Schedule**: shows and programmes, when we can get them (see [the roadmap](docs/DESIGN.md#roadmap))

Stations use their Radio Browser **`stationuuid`** as their id, so any Radio Browser
client can add this data without mapping anything.

Hosted at **https://radio.viboplr.com** (planned). Status: **design / pre-alpha**.

## API (draft)

Same style as Radio Browser: JSON, no key, no account, please send a descriptive `User-Agent`.

| Method | Path | What |
|---|---|---|
| GET | `/json/stations/{uuid}` | Everything we know: status, stream info, now playing, logo |
| GET | `/json/stations/{uuid}/now` | What's playing now (cheap, cacheable) |
| GET | `/json/stations/{uuid}/history?limit=50&before=…` | Songs played, newest first |
| GET | `/json/stations/{uuid}/status` | Online/offline, uptime, last checks |
| GET | `/json/now?uuids=a,b,c` | Now playing for up to 100 stations at once |
| GET | `/json/tracks/search?artist=…&title=…` | Which stations played a song recently |
| GET | `/json/stats` | Stations watched, checks per minute, rows stored |

Asking about a station is what makes us watch it (see "What we watch" in
[DESIGN.md](docs/DESIGN.md)). The first answer for a new station may be empty;
try again a minute later.

## Docs

- [docs/DESIGN.md](docs/DESIGN.md): what's feasible, measured numbers, architecture, roadmap
- [docs/DEPLOY.md](docs/DEPLOY.md): running it on a VPS
- `tools/probe.mjs`: the feasibility probe (`node tools/probe.mjs stations.json`)

## License

MIT
