# rcvbuf-spike

The spike for [issue #4](https://github.com/outcast1000/viboplr-radio-api/issues/4): does a
smaller TCP receive buffer (`SO_RCVBUF`) cut the traffic of a stream check? It isn't part of the
service.

The tool checks each station the way the service does: `GET` with `Icy-MetaData: 1`, read up to
the first metadata block, then close. It does this once per buffer size and reports:

- **app**: bytes the check read (headers and body). The service reports these as `bandwidth.streams`.
- **tcp**: bytes the kernel received on the connection (`TCP_INFO`), read just before closing.
- **iface**: the container's interface counter for the whole batch. This is the real cost. It
  includes data still arriving after the close, packet headers, and checks that timed out.

## Running it

It needs a real Linux host. **Docker Desktop won't do**: it relays container TCP through a proxy
on the host, so the stream server sees the proxy's receive window, not ours.

```bash
# Build a static binary (use --platform linux/amd64 for an x86-64 server)
docker run --rm -v "$PWD":/src -w /src rust:1-alpine sh -c "apk add musl-dev && cargo build --release"
# A station list from Radio Browser
curl -s "https://de1.api.radio-browser.info/json/stations/topclick/100?hidebroken=true" > top100.json
# Run it in a container so the interface counter covers only this tool:
# stations, rounds, sizes in bytes (0 = system default), concurrency
docker run --rm -v "$PWD":/spike:ro alpine:3 /spike/target/release/rcvbuf-spike /spike/top100.json 3 0,4096,8192 32
```

## Results (2026-12-24)

These runs were on the production VPS (Linux 6.8, x86-64, `tcp_rmem` = `4096 131072 6291456`),
against the 100 most-clicked Radio Browser stations, 32 at a time. Linux doubles the value set,
so "4 KB" gives an 8 KB buffer.

Run 1: 3 rounds, 300 checks per size.

| SO_RCVBUF | OK | With title | app B/check | tcp B/check | iface B/check | Median / p90 ms |
|---|---|---|---|---|---|---|
| default | 292 | 147 | 14,426 | 22,913 | 46,365 | 805 / 1953 |
| 8 KB | 292 | 145 | 12,729 | 17,737 | 25,313 | 807 / 2014 |
| 16 KB | 293 | 147 | 14,284 | 21,159 | 34,818 | 775 / 2096 |
| 32 KB | 291 | 146 | 15,066 | 22,918 | 42,823 | 741 / 2013 |
| 64 KB | 292 | 145 | 14,808 | 23,403 | 48,198 | 768 / 2070 |

Run 2: 2 rounds, 200 checks per size.

| SO_RCVBUF | OK | With title | app B/check | tcp B/check | iface B/check | Median / p90 ms |
|---|---|---|---|---|---|---|
| default | 194 | 97 | 15,609 | 24,277 | 49,000 | 793 / 2042 |
| 2 KB | 194 | 95 | 11,748 | 15,570 | 19,464 | 883 / 3359 |
| **4 KB** | 196 | 98 | 11,815 | 16,278 | **20,351** | 826 / 2644 |
| 8 KB | 196 | 98 | 12,880 | 17,877 | 25,486 | 793 / 2205 |

Failures were the same at every size: a few connection failures, two or three `http 503`s, and
0–3 timeouts.

## Findings

- **What a check really costs is about 3× what it reads:** ~47 KB on the wire against ~15 KB
  read. The server starts with a burst, and about a window's worth more is in flight when we
  close. Only `iface` shows that part.
- **Smaller is cheaper, down to about 4 KB:** 4 KB cuts traffic by **58%** (49.0 → 20.4 KB per
  check), and 8 KB by 45–48%. Going down to 2 KB saves only 1 KB more.
- **Success and titles don't change down to 4 KB.** Checks get somewhat slower: at 4 KB the
  median is +4% and the p90 is +0.6 s, still far below the 10 s timeout. At 2 KB the p90 grows
  by 65%.
- **Recommendation: 4 KB** (`RADIO_STREAM_RECV_BUFFER=4096`), or 8 KB if live checks need to be
  faster.
