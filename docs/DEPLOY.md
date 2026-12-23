# Deploying to the VPS (radio.viboplr.com)

Cloudflare (proxied DNS) → Nginx Proxy Manager → `viboplr-radio-api` container.

## 1. Image
GitHub Actions builds `ghcr.io/outcast1000/viboplr-radio-api:latest` on every push to `main`
(and `:X.Y.Z` for a `vX.Y.Z` tag). The first time, make the package public: GitHub → your
profile → Packages → viboplr-radio-api → Package settings → Change visibility. Otherwise
`docker login ghcr.io` on the VPS.

## 2. Container
```bash
mkdir -p /opt/viboplr-radio-api && cd /opt/viboplr-radio-api
curl -O https://raw.githubusercontent.com/outcast1000/viboplr-radio-api/main/docker-compose.yml
curl -o .env https://raw.githubusercontent.com/outcast1000/viboplr-radio-api/main/.env.example   # edit if needed
docker network ls                       # find NPM's network, e.g. npm_default
NPM_NETWORK=npm_default docker compose up -d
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

**SSL:** for Cloudflare "Full (strict)", use a Cloudflare Origin Certificate added as a custom
certificate (or a Let's Encrypt DNS challenge with a Cloudflare API token).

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

**Only let Cloudflare reach the origin.** The app trusts the `CF-Connecting-IP` header, so a
client that reaches NPM directly could fake its IP. Pick one:
- **Firewall:** allow ports 80/443 only from [Cloudflare's IP ranges](https://www.cloudflare.com/ips/), e.g. with `ufw`, or
- **NPM Access List:** "Allow" Cloudflare's ranges, "Deny all", attached to this proxy host, or
- **Cloudflare Tunnel:** no open ports at all.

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
`/json/stats` shows how many stations are in tier 1 and tier 2, checks in the last hour, and clients blocked.

## Resources
~20 MB RAM (limit 128 MB), negligible CPU, ~100 GB/month of traffic, a few hundred MB of disk.

## Backups
History is short-lived by design. If wanted: `docker run --rm -v viboplr-radio-api_radio-data:/d alpine tar czf - /d > backup.tgz`.
