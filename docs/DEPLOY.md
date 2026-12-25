# Deploying to the VPS (radio.viboplr.com)

**Live since 2026-12-24.** Server folder `~/viboplr-radio-api-deploy` (compose file, `.env`,
`update.sh`). The domain was set up with the
[vps-deploy skill](https://github.com/outcast1000/agent-skill-vps-deploy) (`vps.sh domain`):
Cloudflare A record → VPS, Let's Encrypt certificate and NPM proxy host. The record was then
switched to **proxied**.

To update after CI has built a new image: `ssh` to the server, then `~/viboplr-radio-api-deploy/update.sh`.
It pulls anonymously, because the server's saved ghcr.io login belongs to other deploys and may be expired.

Cloudflare (proxied DNS) → Nginx Proxy Manager → `viboplr-radio-api` container.

## 1. Image
GitHub Actions builds `ghcr.io/outcast1000/viboplr-radio-api:latest` on every push to `main`
(and `:X.Y.Z` for a `vX.Y.Z` tag). The first time, make the package public: GitHub → your
profile → Packages → viboplr-radio-api → Package settings → Change visibility. Otherwise
`docker login ghcr.io` on the VPS.

## 2. Container
```bash
mkdir -p ~/viboplr-radio-api-deploy && cd ~/viboplr-radio-api-deploy
curl -O https://raw.githubusercontent.com/outcast1000/viboplr-radio-api/main/docker-compose.yml
curl -o .env https://raw.githubusercontent.com/outcast1000/viboplr-radio-api/main/.env.example   # edit if needed
docker compose up -d                    # joins the external nginx-proxy-manager network
docker compose logs -f
```
No port is published. NPM reaches the container by name over the shared network.

Update: `docker compose pull && docker compose up -d`.

## 3. Nginx Proxy Manager
**Proxy Host:**
- Domain: `radio.viboplr.com`
- Scheme: `http`
- Forward host: `viboplr-radio-api`
- Port: `8080`
- Block common exploits: on
- Websockets: off

**SSL:** request a new Let's Encrypt certificate, as for the other viboplr hosts.
Turn on Force SSL and HTTP/2.

**Advanced (optional, a second rate limit in nginx):**
1. Create `/data/nginx/custom/http_top.conf` in NPM's data volume:
   ```nginx
   limit_req_zone $http_cf_connecting_ip zone=radioapi:10m rate=5r/s;
   ```
2. In the proxy host's Advanced tab add:
   ```nginx
   limit_req zone=radioapi burst=30 nodelay;
   limit_req_status 429;
   ```

**Forged client IPs.** Ports 80/443 are open to everyone, not only Cloudflare. The app
handles that itself: it uses `CF-Connecting-IP` only when NPM's `X-Real-IP` (who actually
connected) is in Cloudflare's ranges. Otherwise it limits by `X-Real-IP`. Restricting 80/443 to
[Cloudflare's IP ranges](https://www.cloudflare.com/ips/) in the firewall is still a good idea,
but it would affect every site on the server.

## 4. Cloudflare
- **DNS:** `radio` record proxied (orange cloud). It already is.
- **SSL/TLS:** Full (strict).
- **Caching:** Cloudflare doesn't cache JSON by default. Add a Cache Rule:
  hostname equals `radio.viboplr.com` AND URI path starts with `/json/` → Eligible for cache,
  Edge TTL: "Use cache-control header". The responses send `max-age=30` (now/station/status) and `60` (history, stats).
- **Rate limiting** (Security → WAF → Rate limiting rules, one rule on the free plan):
  path starts with `/json/` → 100 requests / 10 s per IP → Block for 10 s.

## 5. Checks
```bash
curl -s https://radio.viboplr.com/health
curl -s https://radio.viboplr.com/json/stats | jq
```
`/json/stats` shows how many stations are in each tier, the candidates, the check budget against the expected checks per hour, title sources, servers with a status page, bandwidth per source (streams, platforms, status pages), checks in the last hour, and clients blocked.
It also shows resource use:
```bash
curl -s https://radio.viboplr.com/json/stats | jq '{bandwidth, process}'
```
- `bandwidth.network`: the container's interfaces, received and sent, in total and over the last
  hour. That's the real traffic. `estimated_gb_per_month` is based on it once a minute of samples
  exists (`estimate_from: "network"`).
- `bandwidth.streams` / `radio_browser` / `responses`: what the service itself read or sent, per
  source. Streams count only what was read, so they come to about half of `network`: stream
  servers send a burst of audio on connect that arrives before the connection is closed.
- `process`: CPU seconds and % of one CPU (last minute and average), resident memory, the
  container's CPU and memory limits, and the database size. Linux only; `null` elsewhere.

## Resources
~20 MB RAM (limit 128 MB), negligible CPU, ~100 GB/month of traffic, a few hundred MB of disk.

## Backups
History is short-lived by design. If wanted: `docker run --rm -v viboplr-radio-api_radio-data:/d alpine tar czf - /d > backup.tgz`.
