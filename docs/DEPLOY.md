# Deploying to the VPS (radio.viboplr.com)

The plan, so far. It will be updated when the code exists.

## DNS / TLS
`radio.viboplr.com` currently resolves to Cloudflare addresses, so the record is **proxied**.
Either:
- keep the Cloudflare proxy (free caching of `/now`, hides the VPS IP): set SSL mode **Full (strict)**
  and use a Cloudflare Origin Certificate in Caddy, or
- switch the record to DNS-only and let Caddy get a Let's Encrypt certificate automatically.

## Server
- Node ≥ 24 (built-in `node:sqlite`), no build step, no native modules
- User `radioapi`, app in `/opt/viboplr-radio-api`, data in `/var/lib/viboplr-radio-api`
- systemd unit `viboplr-radio-api.service` (`Restart=always`, `MemoryMax=512M`)
- Caddy as the reverse proxy on :443 → `127.0.0.1:8080`

```caddy
radio.viboplr.com {
    encode zstd gzip
    reverse_proxy 127.0.0.1:8080
}
```

## Resources (v1 target: 2,000 stations watched)
- 1 vCPU, 1 GB RAM, ~5 GB disk
- ~3 Mbit/s outbound-initiated traffic, ~1 TB/month. Check the VPS plan's transfer limit.

## Updates
`git pull && npm ci --omit=dev && systemctl restart viboplr-radio-api`. Later: a GitHub Action over SSH.

## Backups
`sqlite3 radio.sqlite ".backup …"` nightly. History is short-lived by design, so losing it isn't critical.
