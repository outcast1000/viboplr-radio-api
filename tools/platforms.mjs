// Spike (part 2 of the 2026-12-25 plan): can stream platforms' own metadata
// endpoints replace or complement ICY checks? For each station of a Radio
// Browser list it tries, without reading any audio:
//   - Triton (StreamTheWorld): np.tritondigital.com now playing + history
//   - Zeno.fm: api.zeno.fm metadata event stream (first event)
//   - Radio.co: public.radio.co station status + history
//   - per stream server (one request per origin): Icecast status-json.xsl,
//     Shoutcast v2 /stats?json=1, AzuraCast /api/nowplaying
// and, for comparison, one ICY check of the stream (as src/icy.rs does).
//
// Usage: node --dns-result-order=ipv4first tools/platforms.mjs top1000.json [out.json]
// (top1000.json: Radio Browser /json/stations/topclick/1000?hidebroken=true)
import { readFileSync, writeFileSync } from 'node:fs';

const UA = 'ViboplrRadioAPI-spike/0.1 (+https://radio.viboplr.com)';
const stations = JSON.parse(readFileSync(process.argv[2]));
const outPath = process.argv[3];

async function get(url, { timeout = 8000, headers = {}, maxBytes = 512 * 1024, firstEvent = false } = {}) {
  const t0 = Date.now();
  const ac = new AbortController();
  const to = setTimeout(() => ac.abort(), timeout);
  try {
    const res = await fetch(url, { headers: { 'User-Agent': UA, ...headers }, signal: ac.signal, redirect: 'follow' });
    const rd = res.body.getReader();
    const chunks = [];
    let n = 0;
    while (n < maxBytes) {
      const { value, done } = await rd.read();
      if (done) break;
      chunks.push(value);
      n += value.length;
      // An event stream: stop after the first data event.
      if (firstEvent && /\ndata:.*\n/.test(Buffer.concat(chunks).toString('utf8'))) break;
    }
    ac.abort();
    return { status: res.status, ctype: res.headers.get('content-type') || '', body: Buffer.concat(chunks).toString('utf8'), bytes: n, ms: Date.now() - t0 };
  } catch (e) {
    return { status: 0, err: String(e.cause?.code || e.name), bytes: 0, ms: Date.now() - t0 };
  } finally {
    clearTimeout(to);
  }
}

const json = (s) => { try { return JSON.parse(s); } catch { return null; } };

async function icy(url) {
  const t0 = Date.now();
  const ac = new AbortController();
  const to = setTimeout(() => ac.abort(), 10000);
  try {
    if (/\.m3u8(\?|$)/i.test(url)) return { kind: 'hls' };
    const res = await fetch(url, { headers: { 'Icy-MetaData': '1', 'User-Agent': UA }, signal: ac.signal });
    const mi = +res.headers.get('icy-metaint') || 0;
    const server = res.headers.get('server');
    if (!mi) { ac.abort(); return { kind: 'no-icy', server }; }
    const rd = res.body.getReader();
    let buf = Buffer.alloc(0);
    while (buf.length < 200000) {
      const { value, done } = await rd.read();
      if (done) break;
      buf = Buffer.concat([buf, value]);
      if (buf.length > mi) {
        const L = buf[mi] * 16;
        if (buf.length >= mi + 1 + L) {
          const m = buf.subarray(mi + 1, mi + 1 + L).toString('utf8');
          ac.abort();
          return { kind: 'icy', server, title: (m.match(/StreamTitle='(.*?)';/s) || [])[1] || '', bytes: buf.length, ms: Date.now() - t0 };
        }
      }
    }
    ac.abort();
    return { kind: 'icy', server, title: '', bytes: buf.length };
  } catch (e) {
    return { kind: 'error', err: String(e.cause?.code || e.name) };
  } finally {
    clearTimeout(to);
  }
}

// ---------- platform adapters ----------

function tritonMount(u) {
  if (!/streamtheworld\.com$/i.test(u.hostname)) return null;
  const last = u.pathname.split('/').filter(Boolean).pop() || '';
  return last.replace(/\.(mp3|aac|m3u8|pls)$/i, '').replace(/_SC$/i, '') || null;
}

async function triton(u) {
  const mount = tritonMount(u);
  if (!mount) return null;
  // AAC mounts usually share metadata with the base mount name.
  for (const m of [...new Set([mount, mount.replace(/AAC$/i, '')])]) {
    const r = await get(`https://np.tritondigital.com/public/nowplaying?mountName=${encodeURIComponent(m)}&numberToFetch=10&eventType=track`);
    const items = [...(r.body || '').matchAll(/<nowplaying-info[^>]*timestamp="(\d+)"[^>]*>([\s\S]*?)<\/nowplaying-info>/g)];
    if (items.length) {
      const prop = (x, k) => (x.match(new RegExp(`<property name="${k}"><!\\[CDATA\\[([\\s\\S]*?)\\]\\]></property>`)) || [])[1];
      const hist = items.map(([, ts, x]) => ({ at: +ts, artist: prop(x, 'track_artist_name'), title: prop(x, 'cue_title'), duration_ms: +prop(x, 'cue_time_duration') || null }));
      return { platform: 'triton', mount: m, ok: true, bytes: r.bytes, ms: r.ms, now: hist[0], history: hist.length, has_duration: hist.some((h) => h.duration_ms) };
    }
  }
  return { platform: 'triton', mount, ok: false };
}

async function zeno(u) {
  if (!/(^|\.)zeno\.fm$/i.test(u.hostname)) return null;
  const mount = u.pathname.split('/').filter(Boolean).pop();
  if (!mount) return null;
  const r = await get(`https://api.zeno.fm/mounts/metadata/subscribe/${encodeURIComponent(mount)}`, { firstEvent: true, timeout: 8000, headers: { Accept: 'text/event-stream' } });
  const data = (r.body || '').match(/\ndata:(.*)\n/) || (r.body || '').match(/^data:(.*)$/m);
  const ev = data ? json(data[1].trim()) : null;
  const title = ev?.streamTitle ?? null;
  return { platform: 'zeno', mount, ok: !!ev, status: r.status, err: r.err, bytes: r.bytes, ms: r.ms, now: title != null ? { raw: title } : null, history: 0 };
}

async function radioco(u) {
  if (!/(^|\.)radio\.co$/i.test(u.hostname)) return null;
  const id = u.pathname.split('/').filter(Boolean)[0];
  if (!id) return null;
  const r = await get(`https://public.radio.co/stations/${encodeURIComponent(id)}/status`);
  const j = json(r.body);
  return { platform: 'radio.co', id, ok: !!j?.current_track, bytes: r.bytes, ms: r.ms, now: j?.current_track ? { raw: j.current_track.title, at: j.current_track.start_time } : null, history: j?.history?.length || 0, art: !!j?.current_track?.artwork_url };
}

// One request per origin and kind; every station on it reads the result.
const originCache = new Map();
function perOrigin(key, fn) {
  if (!originCache.has(key)) originCache.set(key, fn());
  return originCache.get(key);
}

const asList = (x) => (x == null ? [] : Array.isArray(x) ? x : [x]);
const pathOf = (s) => { try { return new URL(s).pathname; } catch { return s?.startsWith('/') ? s : '/' + (s || ''); } };

async function icecast(u) {
  const r = await perOrigin('ice ' + u.origin, () => get(`${u.origin}/status-json.xsl`, { timeout: 6000 }));
  const j = json((r.body || '').replace(/"title": -,/g, '"title": null,'));
  const sources = asList(j?.icestats?.source);
  if (!j?.icestats) return null;
  const mine = sources.find((s) => pathOf(s.listenurl) === u.pathname) || null;
  return {
    platform: 'icecast', ok: !!mine, mounts: sources.length, bytes: r.bytes, ms: r.ms,
    now: mine ? { raw: mine.title ?? (mine.artist ? `${mine.artist} - ${mine.title}` : null) } : null,
    listeners: mine?.listeners ?? null, peak: mine?.listener_peak ?? null, genre: mine?.genre ?? null, history: 0,
  };
}

async function shoutcast(u) {
  const r = await perOrigin('sc ' + u.origin, () => get(`${u.origin}/stats?json=1`, { timeout: 6000 }));
  const j = json(r.body);
  if (!j || (j.songtitle === undefined && !j.streams)) return null;
  const streams = j.streams ? j.streams : [j];
  const mine = streams.find((s) => s.streampath && pathOf(s.streampath) === u.pathname) || (streams.length === 1 ? streams[0] : null);
  return {
    platform: 'shoutcast2', ok: !!mine, mounts: streams.length, bytes: r.bytes, ms: r.ms,
    now: mine ? { raw: mine.songtitle } : null, listeners: mine?.currentlisteners ?? null, peak: mine?.peaklisteners ?? null,
    next: mine?.nextsongtitle ?? null, history: 0,
  };
}

async function azuracast(u) {
  const r = await perOrigin('az ' + u.origin, () => get(`${u.origin}/api/nowplaying`, { timeout: 6000 }));
  const j = json(r.body);
  if (!Array.isArray(j) || !j[0]?.station) return null;
  const mine = j.find((s) => (s.station.mounts || []).some((m) => pathOf(m.url) === u.pathname || u.pathname.startsWith(`/listen/${s.station.shortcode}/`))) || null;
  return {
    platform: 'azuracast', ok: !!mine, mounts: j.length, bytes: r.bytes, ms: r.ms,
    now: mine ? { raw: mine.now_playing?.song?.text, at: mine.now_playing?.played_at, duration: mine.now_playing?.duration } : null,
    listeners: mine?.listeners?.current ?? null, next: mine?.playing_next?.song?.text ?? null, history: mine?.song_history?.length || 0, art: !!mine?.now_playing?.song?.art,
  };
}

// ---------- run ----------

async function one(s) {
  const url = (s.url_resolved || s.url || '').trim();
  let u;
  try { u = new URL(url); } catch { return { uuid: s.stationuuid, name: s.name, url, bad_url: true }; }
  const out = { uuid: s.stationuuid, name: s.name, url, rank: 0, adapters: [] };
  const platform = (await triton(u)) || (await zeno(u)) || (await radioco(u));
  if (platform) out.adapters.push(platform);
  else {
    for (const f of [icecast, shoutcast, azuracast]) {
      const a = await f(u);
      if (a) out.adapters.push(a);
    }
  }
  out.icy = await icy(url);
  return out;
}

async function pool(items, n, f) {
  const res = new Array(items.length);
  let i = 0;
  await Promise.all(Array.from({ length: n }, async () => {
    while (i < items.length) { const k = i++; res[k] = await f(items[k], k); }
  }));
  return res;
}

const t0 = Date.now();
const results = await pool(stations, 24, async (s, k) => { const r = await one(s); r.rank = k + 1; return r; });
if (outPath) writeFileSync(outPath, JSON.stringify(results, null, 1));

// ---------- summary ----------
const norm = (s) => (s || '').toLowerCase().replace(/[^\p{L}\p{N}]+/gu, '');
const rows = {};
for (const r of results) {
  for (const a of r.adapters || []) {
    const k = a.platform;
    const row = (rows[k] ??= { stations: 0, ok: 0, title: 0, agrees_icy: 0, icy_title: 0, extra_title: 0, history: 0, listeners: 0, bytes: 0, ms: 0 });
    row.stations++;
    if (!a.ok) continue;
    row.ok++;
    row.bytes += a.bytes || 0;
    row.ms += a.ms || 0;
    const t = a.now?.raw || (a.now?.artist ? `${a.now.artist} - ${a.now.title}` : a.now?.title);
    if (t) row.title++;
    if (r.icy?.title) row.icy_title++;
    if (t && r.icy?.title && (norm(r.icy.title).includes(norm(t)) || norm(t).includes(norm(r.icy.title)))) row.agrees_icy++;
    if (t && !r.icy?.title) row.extra_title++;
    if (a.history > 1) row.history++;
    if (a.listeners != null) row.listeners++;
  }
}
for (const row of Object.values(rows)) {
  row.avg_bytes = row.ok ? Math.round(row.bytes / row.ok) : 0;
  row.avg_ms = row.ok ? Math.round(row.ms / row.ok) : 0;
  delete row.bytes; delete row.ms;
}
console.table(rows);
const icyKinds = {};
for (const r of results) icyKinds[r.icy?.kind || 'bad'] = (icyKinds[r.icy?.kind || 'bad'] || 0) + 1;
const icyOk = results.filter((r) => r.icy?.kind === 'icy' && r.icy.bytes);
console.log('ICY checks:', icyKinds, 'with title:', results.filter((r) => r.icy?.title).length,
  'avg bytes read per ICY check:', Math.round(icyOk.reduce((a, r) => a + r.icy.bytes, 0) / Math.max(1, icyOk.length)));
console.log('origins asked:', originCache.size, 'took', Math.round((Date.now() - t0) / 1000), 's');
