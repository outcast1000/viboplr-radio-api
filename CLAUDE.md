# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A single Rust binary (axum + tokio + reqwest/rustls + rusqlite with bundled SQLite) serving
**radio.viboplr.com**. It complements Radio Browser: it reports what stations are playing right
now, their history, their status and stream details. Stations are always keyed by Radio Browser's
`stationuuid`. Public API and limits: `README.md`. Measurements, decisions and roadmap:
`docs/DESIGN.md`. Deployment: `docs/DEPLOY.md`.

## Commands

```bash
cargo run --release                 # http://localhost:8080, DB at ./data/radio.sqlite
set -a; . ./.env; set +a; cargo run --release   # with the admin login (/admin) on localhost
cargo test --locked                 # what CI runs
cargo test cleans_titles             # one test (or group) by name substring
cargo test icy::                   # one module's tests
RUST_LOG=debug cargo run            # logs every check (uuid, title, error)
```

Unit tests live in `#[cfg(test)] mod tests` at the bottom of most modules. The search tests run
against an in-memory database (`Db::open(":memory:")`), and the `stream.rs` tests run probes
against a local TCP server: ICY, Shoutcast v1, chunked, redirects and refused private addresses.
Nothing needs network access.

`tools/probe.mjs` (feasibility), `tools/platforms.mjs` (platform metadata and status pages) and
`tools/rcvbuf-spike/` (a separate Cargo project, issue #4) are measurement tools, not part of the service. Measure network behaviour on a real Linux host:
Docker Desktop relays container TCP through a host proxy, which distorts the results.

## Configuration

Every setting is an env var `RADIO_<NAME>`, read once in `config.rs` (`Config::from_env`). A value
that does not parse falls back to the default with a warning. `.env.example` documents the main
ones. Some exist only in `config.rs`: `RADIO_BIND`, `RADIO_DB_PATH`, `RADIO_USER_AGENT`,
`RADIO_RB_SERVERS`, `RADIO_MAX_READ_BYTES`, `RADIO_ALLOW_PRIVATE_NETWORKS`,
`RADIO_STATION_INFO_TTL_S`, `RADIO_BATCH_MAX`. The admin login's `AUTH_*` settings are the one
exception to the prefix (see `admin/auth.rs`). Secrets use `config::Secret`, which keeps them
out of the `Config` debug output logged at startup. To add a setting, add the field to `Config` and
read it in `from_env`. If operators will want it, document it in `.env.example` too.

## Architecture

`main.rs` builds one shared `Arc<AppState>` (config, `Db`, Radio Browser client, stream HTTP
client, `Limiter`, the `watched` map, stats). It then spawns these background tasks: refreshing
the top list (daily), the scheduler, hourly retention pruning, and limiter cleanup. Finally it
serves the axum router.

**Two ways a station gets checked**, both through `main.rs::check_station` (probe → clean →
`db.save_check`):

1. **Monitored** (`scheduler.rs`): the Radio Browser top N are candidates (`AppState::candidates`,
   `top_rank` in the database). `rebalance` (every 60 s) puts them in the in-memory `watched` map
   in rank order while their expected checks fit in `CHECK_BUDGET_PER_H`, and drops the lowest
   ranked when the total is 10% over. A 1 s tick launches the stations that are due, limited by a
   semaphore (`CHECK_CONCURRENCY`). A station is tier 3 (status only) when it sent no title for
   `TIER3_AFTER_S` or failed `TIER3_FAILS` checks in a row; otherwise tier 1 when its title
   changed within `TIER2_AFTER_S`, and tier 2 if not. The tier only sets the next interval. A
   station's tier state is rebuilt from the database (`Db::watch_state`) when it is admitted, so
   restarts keep it. Only monitored checks pass `record_play = true`, so only they write `plays`
   (history).
2. **On demand** (`api.rs::resolve`): for any other uuid. The steps are: check the uuid's format;
   look in the negative cache of uuids Radio Browser did not know (`AppState::unknown`, 1 h);
   serve a cached result under `ONDEMAND_CACHE_S`; take a single-flight lock per uuid
   (`AppState::inflight_lock`); take tokens from the per-IP and global budgets. Without a token
   the request gets the last known result (`stale`) or a 503. Station details come from Radio
   Browser `byuuid`, cached for `STATION_INFO_TTL_S`. The response's `source` field
   (`monitor`/`cache`/`live`/`stale`/`unavailable`) is part of the public API.

Modules:
- `stream.rs`: the HTTP/1.1 client for stream checks: tokio `TcpSocket` + `tokio-rustls`
  (platform verifier) + `httparse`. It exists to set `SO_RCVBUF` before connecting
  (`RADIO_STREAM_RECV_BUFFER`, default 4 KB), which `reqwest` can't do; that cut traffic per
  check by ~58% (issue #4). It handles redirects, `ICY 200 OK` and chunked bodies. It checks
  every hop's URL with `net::url_allowed` and every resolved address with `net::is_public_ip`;
  keep both. `reqwest` is used only for Radio Browser (`net::api_client`).
- `icy.rs`: `probe` does one GET through `stream.rs`, reads at most `MAX_READ_BYTES`, parses
  `StreamTitle` and the `icy-*` headers. `classify` splits "Artist - Title" and decides `is_song`,
  saying why (station name, URLs, digits and the blocklist are not songs); `doubt` flags odd
  accepted songs for the admin. The repetition rule (`RADIO_REPEAT_*`, `db::Repeat`) is applied
  where titles are stored (`db.rs::apply_title`: a song a monitored station sent more than
  `REPEAT_MAX` times within the window is stored as not a song, its earlier plays in the window
  too, shaped like any non-song) and by `AppState::verdict` for the public `/json/classify`; both
  count through `db::sightings`. The same title back after a blank (an empty metadata block) is
  the play still going, not a new play, so a long track whose title drops out isn't "repeated". `probe_traced` also returns hops, headers and metadata blocks.
- `net.rs`: SSRF checks (`url_allowed`, `is_public_ip`). Stream URLs come from Radio Browser,
  never from clients. Any new outbound fetch of a third-party URL must check every resolved
  address and every redirect the same way.
- `ratelimit.rs`: per-IP token buckets (IPv6 grouped per /64), temporary bans after repeated
  rejections, and the on-demand budgets. Memory is bounded.
- `api.rs`: routes, the `rate_limit` middleware, `client_ip`, and `Cache-Control` headers
  (Cloudflare caches on them). `client_ip` trusts `CF-Connecting-IP` only when the proxy's
  `X-Real-IP` falls in `CLIENT_IP_FROM` (Cloudflare's ranges by default). The landing page is
  `src/index.html`, compiled in with `include_str!`.
- `db.rs`: one `rusqlite::Connection` behind a `Mutex`. Every query runs in `spawn_blocking`
  through `Db::call`. Follow that pattern; never touch the connection from async code directly.
  `track_art` (album and cover art by artist + title, from Triton) is joined into every query
  that returns songs. The schema is the `SCHEMA` constant (WAL, `CREATE TABLE IF NOT EXISTS`). There are no
  migrations, so a change to an existing table needs explicit handling for databases already in
  production.
- `search.rs`: turns `artist`/`title`/`q` into an FTS5 query from words only, so client input
  never reaches SQLite as FTS5 syntax. The `plays_fts` and `now_fts` indexes are kept in sync by
  triggers in `SCHEMA`, and `Db::open` builds them once for databases created before search
  existed. History search orders by rowid (`plays.id` follows time), not `started_at`, so it
  can stop at `limit`; keep plays in time order, inserted and deleted only, except the repetition
  rule's update (`db.rs::mark_repeated`), which keeps `plays_fts` in step by hand. Anything else
  that changes a play's artist or title must do the same (there is no FTS update trigger).
- `metrics.rs`: resource use for `/json/stats`. `Meter` counts bytes (total plus a rolling hour
  in one-minute buckets) for streams, Radio Browser and API responses. CPU, memory and network
  come from `/proc/self/*`, and limits from cgroup v2 `/sys/fs/cgroup`. These are Linux only, so
  they're `null` when running on macOS; check them in Docker. The 60 s maintenance task in
  `main.rs` samples CPU and network.
- `rb.rs`: Radio Browser client. It tries the servers in `RB_SERVERS` in turn.
- `platforms.rs`: titles from Zeno.fm and Triton metadata services (`detect` picks the source by
  stream URL). Fixed hosts, mount names restricted to safe characters, no redirects. The
  scheduler gives these stations two clocks: `next_at` for platform checks (`check_platform`,
  which writes only `now`/`plays` via `Db::save_title`) and `status_at` for an hourly stream
  check that records status only (`with_title = false`). Three platform failures in a row send a
  station back to ICY.
- `admin/`: the operator's pages at `/admin`, only when `Config::admin_enabled`. `auth.rs` is
  "Log in with GitHub" ported from the github-login skill's template: a GitHub App, PKCE, a signed
  start cookie, only verified emails in `AUTH_ALLOWED_EMAILS`, the list re-checked on every
  request, `__Host-` cookies on https. Settings are `config::AdminAuth`, from the skill's `AUTH_*`
  names (not `RADIO_`), validated at startup. Keep the template's checks in any change. `mod.rs` has the `guard` middleware (session or
  401/redirect; POSTs need the session's CSRF token in `x-csrf`; `private, no-store`, CSP) and
  the JSON API under `/admin/api`. The UI is `index.html` + `app.js` + `app.css`, plain JS with
  no build step, compiled in with `include_str!`; station data goes into the page only as text
  nodes. `common_headers` leaves `/admin` without CORS and out of the response byte count.
- `ops.rs`: in-memory, bounded data the admin pages show: recent log lines (a `tracing` layer
  installed in `main`), station events (scheduler and admin actions), rejected and doubtful
  titles, request/check counters per minute, routes, on-demand outcomes, unmonitored uuids asked
  about. Lost on restart by design.
- `overrides.rs`: pinned stations (always monitored, never dropped for the budget), excluded
  ones, the custom title blocklist and a check budget override. Stored in the `admin_*` tables,
  loaded at start, held in `AppState::overrides` (a std `RwLock`; never hold it across `.await`).
  `rebalance` and `refresh_top` apply them, `AppState::classify` passes the blocklist to
  `icy::classify`, and `prune` keeps pinned stations' rows.
- `dupes.rs`: candidates with the same stream (`stream_key`: host, port, path with Shoutcast's
  default-stream aliases folded, query only when it holds a URL) are monitored once. `refresh_top`
  picks one per group (`pick`: titles, ICY, already monitored, rank) into `AppState::same_stream`;
  `effective` gives `rebalance` the candidates in rank order with duplicates replaced. The API reads
  a duplicate's data from that uuid (`api.rs::answering`) and reports `same_stream_as`.
- `listeners.rs`: hourly listener counts from Icecast `/status-json.xsl` and Shoutcast v2
  `/stats?json=1`, one request per server, through `stream.rs` (same address checks). Which
  servers have a page is kept in `AppState::servers`; others are asked again after a day.

## Build and deploy

- `rustls` uses the `ring` provider, installed explicitly in `main`, to avoid aws-lc build
  dependencies. Keep `reqwest` on `rustls-no-provider`.
- The Dockerfile builds a static musl binary on `rust:1-alpine` and runs it as a non-root user
  with `/data` as a volume.
- CI (`.github/workflows/ci.yml`) runs `cargo test --locked`. On a push to `main` it then pushes
  `ghcr.io/outcast1000/viboplr-radio-api:latest`; a `vX.Y.Z` tag also pushes a semver tag.
- Production: `docker-compose.yml` is the compose file used on the VPS. It publishes no port and
  joins the external `nginx-proxy-manager` network. `.github/workflows/deploy.yml` runs
  `~/viboplr-radio-api-deploy/update.sh` on the server over SSH after CI is green on `main`
  (it pulls anonymously on purpose), then checks `/health`. Needs the `VPS_*` repository secrets.
