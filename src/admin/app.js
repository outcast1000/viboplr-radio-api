// Admin pages for the radio API. No framework, no build step. Data from
// stations (titles, names, headers) is untrusted: it only ever goes into the
// page as text nodes or checked attributes, never as HTML.
'use strict';

// ---------- DOM and formatting helpers ----------

function el(tag, attrs, ...children) {
  const e = document.createElement(tag);
  for (const [k, v] of Object.entries(attrs || {})) {
    if (v === null || v === undefined || v === false) continue;
    if (k.startsWith('on')) e.addEventListener(k.slice(2), v);
    else if (k === 'class') e.className = v;
    else if (k === 'style') e.style.cssText = v; // CSSOM: allowed by the page's CSP, unlike style attributes
    else if (k === 'href' || k === 'src') { const u = safeUrl(v); if (u) e.setAttribute(k, u); }
    else e.setAttribute(k, v === true ? '' : String(v));
  }
  append(e, children);
  return e;
}

function append(e, children) {
  for (const c of children.flat(Infinity)) {
    if (c === null || c === undefined || c === false) continue;
    e.append(c instanceof Node ? c : document.createTextNode(String(c)));
  }
  return e;
}

// Relative app links, or http(s) URLs only.
function safeUrl(v) {
  const s = String(v);
  if (s.startsWith('#') || (s.startsWith('/') && !s.startsWith('//'))) return s;
  try { const u = new URL(s); return u.protocol === 'http:' || u.protocol === 'https:' ? u.href : null; } catch { return null; }
}

function svg(tag, attrs) {
  const e = document.createElementNS('http://www.w3.org/2000/svg', tag);
  for (const [k, v] of Object.entries(attrs || {})) e.setAttribute(k, v);
  return e;
}

const nf = new Intl.NumberFormat();
const num = (n) => (n === null || n === undefined ? '–' : nf.format(n));
const pct = (v, d = 1) => (v === null || v === undefined ? '–' : `${(v * 100).toFixed(d)}%`);
function bytes(n) {
  if (n === null || n === undefined) return '–';
  const u = ['B', 'KB', 'MB', 'GB', 'TB']; let i = 0;
  while (n >= 1024 && i < u.length - 1) { n /= 1024; i++; }
  return `${n.toFixed(i && n < 10 ? 1 : 0)} ${u[i]}`;
}
function dur(s) {
  if (s === null || s === undefined) return '–';
  const neg = s < 0; s = Math.abs(Math.round(s));
  const out = s < 60 ? `${s}s` : s < 3600 ? `${Math.floor(s / 60)}m ${s % 60}s` : s < 86400 ? `${Math.floor(s / 3600)}h ${Math.floor((s % 3600) / 60)}m` : `${Math.floor(s / 86400)}d ${Math.floor((s % 86400) / 3600)}h`;
  return neg ? `-${out}` : out;
}
const ago = (s) => (s === null || s === undefined ? '–' : `${dur(s)} ago`);
const sinceTs = (ts) => (ts ? ago(Math.floor(Date.now() / 1000) - ts) : '–');
function time(ts) {
  if (!ts) return '–';
  const d = new Date(ts * 1000);
  const today = new Date().toDateString() === d.toDateString();
  return today ? d.toLocaleTimeString() : d.toLocaleString();
}

function pill(text, cls, title) { return el('span', { class: `pill ${cls || ''}`, title }, text); }
function tierPill(w, sameAs) {
  if (!w && sameAs) return el('a', { href: `#/station/${sameAs.uuid}`, title: `Same stream as ${sameAs.name}: answered from its checks` }, pill(`same stream as #${sameAs.rank ?? '–'}`, 't1'));
  if (!w) return pill('not monitored', '');
  return pill(w.tier === 3 ? `tier 3 · ${w.tier3_reason}` : `tier ${w.tier}`, `t${w.tier}`);
}
function modePill(mode) { return mode ? pill(mode === 'pin' ? 'pinned' : 'excluded', mode) : null; }
function okPill(ok, err) {
  if (ok === null || ok === undefined) return pill('never checked', '');
  return ok ? pill('ok', 'ok') : pill(err || 'failed', 'bad');
}
function stationLink(uuid, name) { return el('a', { href: `#/station/${uuid}` }, name || uuid); }

function kv(pairs) {
  const d = el('div', { class: 'kv' });
  for (const [k, v] of pairs) append(d, [el('div', {}, k), el('div', {}, v === null || v === undefined || v === '' ? '–' : v)]);
  return d;
}

function card(title, ...body) { return el('div', { class: 'card' }, title ? el('h2', {}, title) : null, ...body); }

// A line over the last 60 minutes, oldest first.
function spark(values, opts = {}) {
  const w = 300, h = 56, max = Math.max(1, ...values);
  const pts = values.map((v, i) => `${(i / Math.max(1, values.length - 1)) * w},${h - 2 - (v / max) * (h - 6)}`);
  const s = svg('svg', { viewBox: `0 0 ${w} ${h}`, preserveAspectRatio: 'none', class: `spark ${opts.bad ? 'bad' : ''}` });
  s.append(svg('polygon', { points: `0,${h} ${pts.join(' ')} ${w},${h}` }), svg('polyline', { points: pts.join(' ') }));
  return s;
}
function chart(title, values, fmt = num, opts = {}) {
  const total = values.reduce((a, b) => a + b, 0);
  const last = values.length > 1 ? values[values.length - 2] : 0; // the current minute is incomplete
  return card(title, spark(values, opts), el('div', { class: 'legend' },
    el('span', {}, `last full minute: ${fmt(last)}`), el('span', {}, `hour: ${fmt(total)}`), el('span', {}, `peak: ${fmt(Math.max(0, ...values))}/min`)));
}

function table(headers, rows, opts = {}) {
  const t = el('table', {}, el('thead', {}, el('tr', {}, headers.map((h) => el('th', { class: h.num ? 'num' : '' }, h.label || h)))));
  const tb = el('tbody');
  if (!rows.length) tb.append(el('tr', {}, el('td', { colspan: headers.length, class: 'muted' }, opts.empty || 'Nothing yet.')));
  for (const r of rows) tb.append(r);
  t.append(tb);
  return opts.bare ? t : el('div', { class: 'table-wrap' }, t);
}

let toastTimer;
function toast(msg, bad) {
  const t = document.getElementById('toast');
  t.textContent = msg; t.className = bad ? 'bad' : ''; t.hidden = false;
  clearTimeout(toastTimer); toastTimer = setTimeout(() => { t.hidden = true; }, bad ? 7000 : 3000);
}

// ---------- API ----------

let csrf = '';

async function api(path, opts = {}) {
  const r = await fetch(`/admin/api/${path}`, { credentials: 'same-origin', ...opts });
  if (r.status === 401) { location.href = '/admin'; throw new Error('signed out'); }
  const body = await r.json().catch(() => ({}));
  if (!r.ok) throw new Error(body.error || `HTTP ${r.status}`);
  return body;
}
function post(path, body) {
  return api(path, { method: 'POST', headers: { 'content-type': 'application/json', 'x-csrf': csrf }, body: JSON.stringify(body || {}) });
}
// Runs an action from a button, with feedback.
async function act(btn, fn, okMsg) {
  if (btn) btn.disabled = true;
  try { const r = await fn(); if (okMsg) toast(typeof okMsg === 'function' ? okMsg(r) : okMsg); return r; } catch (e) { toast(e.message, true); return null; } finally { if (btn) btn.disabled = false; }
}

// ---------- views ----------
// A view renders into `root` and returns a refresh function (or null). The
// router calls it every `every` seconds while the view is shown.

const views = {};

views.overview = { every: 15, title: 'Overview', async render(root) {
  const d = await api('overview');
  const s = d.stats, b = s.bandwidth, p = s.process, ser = d.series;
  const t = [s.tier1, s.tier2, s.tier3], tot = Math.max(1, s.monitored);
  const tierBar = el('div', { class: 'bar' }, t.map((n, i) => el('span', { style: `width:${(n / tot) * 100}%;background:var(--t${i + 1})` })));
  const budget = s.check_budget_per_h || 0, used = s.expected_checks_per_h || 0;
  const budgetBar = el('div', { class: 'bar' }, el('span', { style: `width:${budget ? Math.min(100, (used / budget) * 100) : 100}%;background:${budget && used > budget ? 'var(--bad)' : 'var(--accent)'}` }));
  const od = Object.entries(d.ondemand || {}).sort((a, b2) => b2[1] - a[1]);
  root.replaceChildren(
    el('div', { class: 'grid' },
      card('Monitoring', el('div', { class: 'big' }, `${num(s.monitored)} `, el('span', { class: 'muted small' }, `of ${num(s.candidates)} candidates`)), tierBar,
        el('div', { class: 'legend' }, t.map((n, i) => el('span', {}, el('span', { class: 'dot', style: `background:var(--t${i + 1})` }), `tier ${i + 1}: ${num(n)}`))),
        el('div', { class: 'small muted' }, 'Title sources: ', Object.entries(s.title_sources || {}).map(([k, v]) => `${k} ${v}`).join(' · ')),
        el('div', { class: 'small muted' }, `Pinned ${d.overrides.pinned} · excluded ${d.overrides.excluded} · duplicates merged ${s.duplicate_candidates}`)),
      card('Check budget', el('div', { class: 'big' }, num(used), el('span', { class: 'muted small' }, ` / ${budget ? num(budget) : '∞'} per hour expected`)), budgetBar,
        kv([['Checks last hour', num(s.checks_last_hour)], ['Budget from', d.overrides.budget !== null ? 'admin override' : 'config'], ['Intervals', `${dur(s.tier1_interval_s)} / ${dur(s.tier2_interval_s)} / ${dur(s.tier3_interval_s)}`]])),
      card('Bandwidth', el('div', { class: 'big' }, `${b.last_hour_mbit_s} `, el('span', { class: 'muted small' }, 'Mbit/s')),
        kv([['Per month (est.)', `${b.estimated_gb_per_month} GB`], ['Estimate from', b.estimate_from], ['Streams, last hour', bytes(b.streams.last_hour_bytes)], ['Responses, last hour', bytes(b.responses.last_hour_bytes)], ['Radio Browser, last hour', bytes(b.radio_browser.last_hour_bytes)]])),
      card('Process', kv([['CPU (1 min)', p.cpu_percent_1m === null ? '– (Linux only)' : `${p.cpu_percent_1m}%`], ['CPU limit', p.cpu_limit ?? '–'], ['Memory', `${bytes(p.rss_bytes)} / ${p.memory_limit_bytes ? bytes(p.memory_limit_bytes) : '–'}`], ['Database', bytes(p.db_bytes)], ['Version', s.version], ['Up for', dur(s.uptime_s)]])),
      card('Data', kv([['Plays stored', num(s.plays_stored)], ['Stations known', num(s.stations_known)], ['Status pages', num(s.servers_with_status_page)], ['Platform checks', num(s.platform_checks)], ['Scheduled checks', num(s.scheduled_checks)]])),
      card('Clients and on-demand', kv([['Rate limited', num(s.rate_limited)], ['Clients tracked', num(s.clients_tracked)], ['Clients blocked', num(s.clients_blocked)], ['Live checks', num(s.live_checks)], ['Live denied', num(s.live_denied)]]),
        el('div', { class: 'small muted', style: 'margin-top:.5em' }, od.length ? od.map(([k, v]) => `${k} ${num(v)}`).join(' · ') : 'No on-demand lookups yet.'))),
    el('div', { class: 'grid' },
      chart('API requests / min', ser.requests), chart('Rate limited / min', ser.limited, num, { bad: true }),
      chart('Stream checks / min', ser.checks), chart('Failed checks / min', ser.check_failures, num, { bad: true }),
      chart('Stream bytes / min', ser.stream_bytes, bytes), chart('Response bytes / min', ser.response_bytes, bytes)),
    el('div', { class: 'grid wide' },
      card('Recent warnings and errors', d.alerts.length ? table(['Time', 'Level', 'Message'], d.alerts.map((l) => el('tr', {}, el('td', {}, time(l.at)), el('td', { class: `level-${l.level}` }, l.level), el('td', { class: 'wrap' }, l.message))), { bare: true }) : el('p', { class: 'muted' }, 'None since the start.'), el('a', { href: '#/logs' }, 'All logs →')),
      card('Recent station events', eventsTable(d.events, true), el('a', { href: '#/logs?tab=events' }, 'All events →'))),
  );
} };

function eventsTable(events, withStation) {
  return table(['Time', withStation ? 'Station' : null, 'Event', 'Detail'].filter(Boolean),
    events.map((e) => el('tr', {}, el('td', {}, time(e.at)), withStation ? el('td', {}, stationLink(e.uuid, e.name)) : null, el('td', {}, e.kind), el('td', { class: 'wrap' }, e.detail))),
    { bare: true, empty: 'No events yet.' });
}

// Stations: filters survive navigation.
const stFilter = { q: '', status: 'all', source: '', kind: '', sort: 'rank', dir: 1 };
let stDraw = () => {};

views.stations = { every: 30, title: 'Stations', async render(root, first) {
  const d = await api('stations');
  if (first || !root.querySelector('.toolbar')) {
    const set = (k) => (e) => { stFilter[k] = e.target.value; stDraw(); };
    const opt = (v, label, cur) => el('option', { value: v, selected: v === cur }, label);
    root.replaceChildren(
      el('h1', {}, 'Stations'),
      el('div', { class: 'toolbar' },
        el('input', { type: 'search', placeholder: 'Name, uuid or title…', value: stFilter.q, oninput: set('q') }),
        el('select', { onchange: set('status') }, [['all', 'All candidates'], ['watched', 'Monitored'], ['unwatched', 'Not monitored'], ['t1', 'Tier 1'], ['t2', 'Tier 2'], ['t3', 'Tier 3 (all)'], ['t3fail', 'Tier 3: failing'], ['t3title', 'Tier 3: no title'], ['down', 'Last check failed'], ['pin', 'Pinned'], ['exclude', 'Excluded'], ['dup', 'Duplicates']].map(([v, l]) => opt(v, l, stFilter.status))),
        el('select', { onchange: set('source') }, [['', 'Any title source'], ['icy', 'ICY'], ['zeno', 'Zeno.fm'], ['triton', 'Triton']].map(([v, l]) => opt(v, l, stFilter.source))),
        el('select', { onchange: set('kind') }, [['', 'Any stream kind'], ['icy', 'icy'], ['no-icy', 'no-icy'], ['hls', 'hls'], ['none', 'unknown']].map(([v, l]) => opt(v, l, stFilter.kind))),
        el('span', { class: 'muted', id: 'st-count' })),
      el('div', { id: 'st-table' }));
  }
  const all = d.stations;
  function matches(s) {
    const w = s.watched, r = s.row, f = stFilter;
    if (f.q) {
      const q = f.q.toLowerCase();
      if (!(s.name || '').toLowerCase().includes(q) && !s.uuid.includes(q) && !(r.now_raw || '').toLowerCase().includes(q)) return false;
    }
    const st = {
      all: true, watched: !!w, unwatched: !w, t1: w && w.tier === 1, t2: w && w.tier === 2, t3: w && w.tier === 3,
      t3fail: w && w.tier3_reason === 'failing', t3title: w && w.tier3_reason === 'no title', down: r.last_ok === false, pin: s.mode === 'pin', exclude: s.mode === 'exclude', dup: !!s.same_as,
    }[f.status];
    if (!st) return false;
    const src = w ? w.source : s.platform;
    if (f.source && src !== f.source) return false;
    if (f.kind && (r.kind || 'none') !== f.kind) return false;
    return true;
  }
  const key = {
    rank: (s) => s.rank ?? 1e9, name: (s) => (s.name || '').toLowerCase(), tier: (s) => (s.watched ? s.watched.tier : 9),
    last: (s) => -(s.row.last_check_at || 0), uptime: (s) => s.row.uptime_24h ?? 2, next: (s) => (s.watched ? s.watched.next_in_s : 1e12), listeners: (s) => -(s.row.listeners ?? -1),
  };
  function draw() {
    const rows = all.filter(matches);
    const k = key[stFilter.sort] || key.rank;
    rows.sort((a, b) => { const x = k(a), y = k(b); return (x < y ? -1 : x > y ? 1 : 0) * stFilter.dir; });
    root.querySelector('#st-count').textContent = `${rows.length} of ${all.length}`;
    const head = (label, sortKey, numCol) => el('th', { class: `sort ${numCol ? 'num' : ''}`, onclick: () => { stFilter.dir = stFilter.sort === sortKey ? -stFilter.dir : 1; stFilter.sort = sortKey; draw(); } },
      label, stFilter.sort === sortKey ? (stFilter.dir > 0 ? ' ▲' : ' ▼') : '');
    const t = el('table', {}, el('thead', {}, el('tr', {}, head('#', 'rank', true), head('Station', 'name'), head('Tier', 'tier'), el('th', {}, 'Source'), el('th', {}, 'Kind'), head('Last check', 'last'), head('Up 24h', 'uptime', true), el('th', {}, 'Now'), head('Next', 'next', true), head('Listeners', 'listeners', true))));
    const tb = el('tbody');
    for (const s of rows.slice(0, 1500)) {
      const w = s.watched, r = s.row;
      tb.append(el('tr', { class: 'link', onclick: () => { location.hash = `#/station/${s.uuid}`; } },
        el('td', { class: 'num' }, s.rank ?? '–'),
        el('td', {}, el('a', { href: `#/station/${s.uuid}` }, s.name), ' ', modePill(s.mode)),
        el('td', {}, tierPill(w, s.same_as)),
        el('td', {}, w ? w.source : el('span', { class: 'muted' }, s.platform)),
        el('td', {}, r.kind || '–'),
        el('td', {}, r.last_check_at ? [okPill(r.last_ok, r.last_error), ' ', el('span', { class: 'muted small' }, sinceTs(r.last_check_at))] : '–'),
        el('td', { class: 'num' }, pct(r.uptime_24h, 0)),
        el('td', { class: `wrap ${r.now_is_song ? '' : 'not-song'}` }, r.now_raw || ''),
        el('td', { class: 'num' }, w ? (w.running ? 'running' : dur(w.next_in_s)) : '–'),
        el('td', { class: 'num' }, num(r.listeners))));
    }
    if (!rows.length) tb.append(el('tr', {}, el('td', { colspan: 10, class: 'muted' }, 'No station matches.')));
    t.append(tb);
    root.querySelector('#st-table').replaceChildren(el('div', { class: 'table-wrap' }, t));
  }
  stDraw = draw;
  draw();
} };

views.station = { every: 30, title: 'Station', async render(root, first, uuid) {
  const d = await api(`stations/${uuid}`);
  const s = d.station || {}, w = d.watched, n = d.now;
  if (first) root.replaceChildren(el('div', { id: 'stn' }), el('div', { id: 'probe' }));
  const box = root.querySelector('#stn');
  const btnProbe = el('button', { class: 'primary', onclick: (e) => runProbe(e.target, uuid) }, 'Probe (dry run)');
  const btnCheck = el('button', { onclick: (e) => act(e.target, () => post(`stations/${uuid}/check`), (r) => (r.scheduled ? 'Scheduled for the next tick' : `Checked: ${r.ok ? 'ok' : 'failed'}`)).then(() => setTimeout(refreshNow, 2500)) }, 'Check now');
  const setMode = (m) => (e) => act(e.target, () => post(`stations/${uuid}/mode`, { mode: m }), 'Saved').then(() => setTimeout(refreshNow, 800));
  const rules = (x) => (x ? el('span', {}, x.is_song ? pill('song', 'ok') : pill(x.reason, 'warn'), x.doubt ? [' ', pill(`doubt: ${x.doubt}`, 'warn')] : null) : '–');
  const checks = [...d.checks].reverse();
  box.replaceChildren(
    el('h1', {}, s.favicon ? el('img', { class: 'logo', src: s.favicon, alt: '', referrerpolicy: 'no-referrer' }) : null, s.name || uuid, tierPill(w), modePill(d.mode)),
    el('div', { class: 'muted small', style: 'margin:-.4em 0 .8em' }, el('code', {}, uuid),
      s.homepage ? [' · ', el('a', { href: s.homepage, target: '_blank', rel: 'noopener noreferrer' }, 'homepage')] : null,
      ' · ', el('a', { href: `/json/stations/${uuid}`, target: '_blank' }, 'public JSON'),
      s.countrycode ? ` · ${s.countrycode}` : null, s.tags ? ` · ${s.tags}` : null),
    d.same_as ? el('p', { class: 'card' }, 'Radio Browser lists this stream again as ', stationLink(d.same_as.uuid, d.same_as.name),
      '. Only that one is checked; the API answers for this station from its data.') : null,
    d.duplicates.length ? el('p', { class: 'card' }, 'Also listed in Radio Browser as ', d.duplicates.map((x, i) => [i ? ', ' : '', stationLink(x.uuid, x.name)]),
      '. Those are answered from this station\'s checks.') : null,
    el('div', { class: 'actions' }, btnProbe, btnCheck,
      d.mode === 'pin' ? el('button', { onclick: setMode('none') }, 'Unpin') : el('button', { onclick: setMode('pin') }, 'Pin (always monitor)'),
      d.mode === 'exclude' ? el('button', { onclick: setMode('none') }, 'Include again') : el('button', { class: 'danger', onclick: setMode('exclude') }, 'Exclude (never monitor)')),
    el('div', { class: 'grid' },
      card('Scheduler', w ? kv([['Rank', w.rank || 'pinned'], ['Tier', tierPill(w)], ['Title source', w.source], ['Next title check', w.running ? 'running' : `in ${dur(w.next_in_s)}`], w.status_in_s !== null ? ['Next status check', `in ${dur(w.status_in_s)}`] : null, ['Failures in a row', w.fails], ['Platform failures', w.platform_fails], ['Checks/h (avg)', w.checks_per_h], ['Budget cost/h', w.expected_per_h], ['Title changed', ago(w.last_change_ago_s)], ['Last title', w.titled ? ago(w.last_title_ago_s) : 'none yet']].filter(Boolean)) : el('p', { class: 'muted' }, d.mode === 'exclude' ? 'Excluded: never monitored.' : 'Not monitored: checked only when someone asks.')),
      card('Now playing', n ? kv([['Raw', el('span', { class: 'mono' }, n.raw ?? '(none)')], ['Stored as', n.is_song ? `${n.artist} — ${n.title}` : el('span', { class: 'not-song' }, 'not a song')], ['Current rules', rules(n.now_rules)], ['Since', sinceTs(n.since)], ['Checked', sinceTs(n.checked_at)], ['Album', n.album], ['Art', n.art_url ? el('a', { href: n.art_url, target: '_blank', rel: 'noopener noreferrer' }, 'cover') : null]]) : el('p', { class: 'muted' }, 'Nothing yet.')),
      card('Stream', kv([['URL', s.url ? el('span', { class: 'mono' }, s.url) : null], ['Platform', d.platform], ['Kind', d.stream?.kind], ['Content type', d.stream?.content_type], ['Server', d.stream?.server], ['ICY name', d.stream?.icy_name], ['Genre', d.stream?.icy_genre], ['Bitrate', d.stream?.icy_br || s.bitrate], ['metaint', d.stream?.metaint], ['Codec', s.codec]])),
      card('Health', kv([['Uptime 24h', pct(d.uptime.uptime_24h)], ['Uptime 7d', pct(d.uptime.uptime_7d)], ['Checks 24h', d.uptime.checks_24h], ['Listeners', d.listeners ? `${num(d.listeners.current)} (peak ${num(d.listeners.peak)}, ${d.listeners.source}, ${sinceTs(d.listeners.at)})` : null]]),
        el('div', { class: 'strip', title: 'Last 100 checks, oldest first' }, checks.map((c) => el('span', { class: c.ok ? '' : 'fail', title: `${time(c.at)} ${c.ok ? 'ok' : c.error || 'failed'}${c.ttfb_ms ? ` · ${c.ttfb_ms} ms` : ''}` }))))),
    el('div', { class: 'grid wide' },
      card('Checks', table(['Time', 'Result', 'HTTP', { label: 'TTFB', num: true }], d.checks.slice(0, 25).map((c) => el('tr', {}, el('td', {}, time(c.at)), el('td', {}, okPill(c.ok, c.error)), el('td', {}, c.http_status ?? '–'), el('td', { class: 'num' }, c.ttfb_ms ? `${c.ttfb_ms} ms` : '–'))), { bare: true })),
      card('Events', eventsTable(d.events, false))),
    card('History (all titles, newest first)', el('p', { class: 'small muted' }, 'Rows where the current rules decide differently from when the title was stored are highlighted.'),
      table(['Time', 'Raw', 'Stored', 'Current rules'], d.plays.map((p) => el('tr', { class: p.now_rules.is_song !== p.is_song ? 'changed' : '' },
        el('td', {}, time(p.at)), el('td', { class: 'wrap mono' }, p.raw), el('td', {}, p.is_song ? `${p.artist} — ${p.title}` : el('span', { class: 'not-song' }, 'not a song')), el('td', {}, rules(p.now_rules)))), { bare: true, empty: 'No history: only monitored stations keep one.' })),
  );
} };

async function runProbe(btn, uuid) {
  const box = document.getElementById('probe');
  box.replaceChildren(card('Probe', el('p', { class: 'muted' }, 'Connecting…')));
  const r = await act(btn, () => post(`stations/${uuid}/probe`));
  if (!r) { box.replaceChildren(); return; }
  const tr = r.trace || {}, t = r.title, pf = r.platform;
  box.replaceChildren(card(`Probe at ${new Date().toLocaleTimeString()} (not saved)`,
    el('div', { class: 'grid' },
      el('div', {}, kv([['Result', okPill(r.ok, r.error)], ['HTTP', r.http_status], ['TTFB', r.ttfb_ms ? `${r.ttfb_ms} ms` : null], ['Took', `${r.elapsed_ms} ms`], ['Read', bytes(r.bytes)], ['Kind', r.info?.kind], ['metaint', r.info?.metaint]])),
      el('div', {}, kv([['Title', t ? el('span', { class: 'mono' }, t.raw) : '(none)'], ['Cleaned', t ? (t.is_song ? `${t.artist} — ${t.title}` : el('span', { class: 'not-song' }, 'not a song')) : null], ['Reason', t ? t.reason : null], ['Doubt', t?.doubt]])),
      pf ? el('div', {}, el('h2', {}, `Platform: ${pf.source}`), kv(pf.ok ? [['Raw', pf.raw], ['Cleaned', pf.cleaned ? (pf.cleaned.is_song ? `${pf.cleaned.artist} — ${pf.cleaned.title}` : `not a song (${pf.cleaned.reason})`) : null], ['Album', pf.album], ['Ends', pf.ends_at ? time(pf.ends_at) : null], ['Mount', pf.mount], ['Read', bytes(pf.bytes)]] : [['Error', el('span', { class: 'bad' }, pf.error)]])) : null),
    el('h2', { style: 'margin-top:1em' }, 'Requests'),
    el('div', { class: 'mono small' }, (tr.hops || []).map(([u, st]) => el('div', {}, `${st} → ${u}`)), tr.url ? el('div', {}, `${r.http_status ?? ''} ${tr.url}`) : el('div', {}, r.url)),
    tr.headers && tr.headers.length ? [el('h2', { style: 'margin-top:1em' }, 'Response headers'), table(['Header', 'Value'], tr.headers.map(([k, v]) => el('tr', {}, el('td', { class: 'mono' }, k), el('td', { class: 'mono wrap' }, v))), { bare: true })] : null,
    tr.meta_blocks && tr.meta_blocks.length ? [el('h2', { style: 'margin-top:1em' }, 'ICY metadata blocks'), tr.meta_blocks.map((m, i) => el('pre', { style: 'margin-bottom:.4em' }, `#${i + 1}: ${m === '' ? '(empty)' : m}`))] : null));
}

views.titles = { every: 30, title: 'Titles', async render(root, first) {
  const d = await api('titles');
  if (first) {
    const raw = el('input', { type: 'text', placeholder: 'Raw StreamTitle, e.g. Artist - Title', style: 'flex:2;min-width:18em', id: 'tt-raw' });
    const name = el('input', { type: 'text', placeholder: 'Station name (optional)', style: 'flex:1;min-width:10em', id: 'tt-name' });
    const out = el('div', { id: 'tt-out', class: 'small' });
    let timer;
    const test = () => { clearTimeout(timer); timer = setTimeout(async () => {
      if (!raw.value.trim()) { out.replaceChildren(); return; }
      const r = await api(`classify?raw=${encodeURIComponent(raw.value)}&name=${encodeURIComponent(name.value)}`).catch((e) => ({ error: e.message }));
      out.replaceChildren(r.error ? el('span', { class: 'bad' }, r.error) : r.is_song ? [pill('song', 'ok'), ` artist: ${r.artist} · title: ${r.title}`, r.doubt ? [' ', pill(`doubt: ${r.doubt}`, 'warn')] : null] : [pill('not a song', 'bad'), ` ${r.reason}`]);
    }, 200); };
    raw.addEventListener('input', test); name.addEventListener('input', test);
    root.replaceChildren(el('h1', {}, 'Titles'),
      card('Try the cleaning rules', el('div', { class: 'toolbar' }, raw, name), out),
      el('div', { class: 'section' }), el('div', { id: 'tt-block' }),
      el('div', { class: 'tabs', style: 'margin-top:1em' },
        el('button', { id: 'tab-rej', class: 'active', onclick: () => { tab = 'rejected'; ttDraw(); } }, 'Rejected'),
        el('button', { id: 'tab-dbt', onclick: () => { tab = 'doubtful'; ttDraw(); } }, 'Doubtful songs'),
        el('select', { id: 'tt-reason', onchange: () => ttDraw() })),
      el('p', { class: 'small muted' }, 'New titles since the last start (500 kept of each). "Rejected": not counted as songs. "Doubtful": accepted, but something looks off.'),
      el('div', { id: 'tt-list' }));
  }
  root.querySelector('#tt-block').replaceChildren(blocklistCard(d.builtin, d.custom, () => refreshNow()));
  const list = () => d[tab];
  function draw() {
    root.querySelector('#tab-rej').classList.toggle('active', tab === 'rejected');
    root.querySelector('#tab-dbt').classList.toggle('active', tab === 'doubtful');
    const sel = root.querySelector('#tt-reason');
    const cur = sel.value;
    const reasons = [...new Set(list().map((x) => x.reason))].sort();
    sel.replaceChildren(el('option', { value: '' }, 'Every reason'), reasons.map((r) => el('option', { value: r, selected: r === cur }, r)));
    const rows = list().filter((x) => !sel.value || x.reason === sel.value);
    root.querySelector('#tt-list').replaceChildren(table(['Time', 'Station', 'Raw', 'Reason', ''], rows.map((x) => el('tr', {},
      el('td', {}, time(x.at)), el('td', {}, stationLink(x.uuid, x.name)), el('td', { class: 'mono wrap' }, x.raw),
      el('td', {}, x.reason, x.artist ? el('div', { class: 'small muted' }, `${x.artist} — ${x.title}`) : null),
      el('td', {}, el('button', { class: 'small', onclick: () => { const i = document.getElementById('tt-raw'); i.value = x.raw; document.getElementById('tt-name').value = x.name; i.dispatchEvent(new Event('input')); document.getElementById('bl-input').value = x.raw.toLowerCase(); window.scrollTo({ top: 0, behavior: 'smooth' }); } }, 'Try')))), { empty: 'None yet.' }));
  }
  ttDraw = draw;
  draw();
} };
let tab = 'rejected';
let ttDraw = () => {};

function blocklistCard(builtin, custom, after) {
  // Re-rendered on refresh: keep what was being typed.
  const typed = document.getElementById('bl-input')?.value || '';
  const input = el('input', { type: 'text', id: 'bl-input', placeholder: 'Phrase, e.g. "werbeblock"', style: 'min-width:18em', value: typed });
  const add = el('button', { class: 'primary', onclick: (e) => act(e.target, () => post('blocklist', { phrase: input.value }), 'Added').then((r) => { if (r) { input.value = ''; after(); } }) }, 'Add');
  return card('Blocklist', el('p', { class: 'small muted' }, 'A title containing one of your phrases (as whole words, any case) is not a song. Applies to new titles from now on.'),
    el('div', { class: 'toolbar' }, input, add),
    el('div', { class: 'chips', style: 'margin-bottom:.6em' }, custom.length ? custom.map((p) => el('span', { class: 'chip' }, p, el('button', { title: 'Remove', onclick: (e) => act(e.target, () => post('blocklist', { phrase: p, remove: true }), 'Removed').then(after) }, '×'))) : el('span', { class: 'muted small' }, 'No phrases of your own yet.')),
    el('div', { class: 'small muted' }, 'Built in (a title that is, or starts with, one of these): ', builtin.join(', ')));
}

views.traffic = { every: 15, title: 'Traffic', async render(root) {
  const d = await api('traffic');
  const L = d.limits;
  const routes = Object.entries(d.routes).sort((a, b) => b[1] - a[1]);
  const od = Object.entries(d.ondemand).sort((a, b) => b[1] - a[1]);
  root.replaceChildren(el('h1', {}, 'Traffic'),
    el('p', { class: 'small muted' }, 'Requests that reached the service. Cloudflare answers cached ones itself, so these are only part of the traffic.'),
    el('div', { class: 'grid' }, chart('Requests / min', d.series.requests), chart('Rate limited / min', d.series.limited, num, { bad: true }),
      card('Limits', kv([['Per IP', `${L.per_ip_per_min}/min`], ['On-demand per IP', `${L.ondemand_per_ip_per_min}/min`], ['On-demand total', `${L.ondemand_global_per_min}/min`], ['Ban after', `${L.ban_after_rejects} refusals`], ['Ban for', dur(L.ban_duration_s)], ['Clients tracked', num(d.tracked)], ['Banned now', num(d.banned)]]))),
    el('div', { class: 'grid wide' },
      card('Routes', table(['Route', { label: 'Requests', num: true }], routes.map(([k, v]) => el('tr', {}, el('td', { class: 'mono' }, k), el('td', { class: 'num' }, num(v)))), { bare: true })),
      card('On-demand lookups', table(['Outcome', { label: 'Count', num: true }], od.map(([k, v]) => el('tr', {}, el('td', {}, k), el('td', { class: 'num' }, num(v)))), { bare: true, empty: 'None yet.' }))),
    card('Clients', el('div', { class: 'toolbar' }, el('button', { onclick: (e) => act(e.target, () => post('unban', {}), (r) => `Lifted ${r.lifted} ban(s)`).then(refreshNow) }, 'Lift every ban')),
      table(['Client', { label: 'Requests', num: true }, { label: 'Refused', num: true }, 'First seen', 'Last seen', 'Ban', ''], d.clients.map((c) => el('tr', {},
        el('td', { class: 'mono' }, c.key), el('td', { class: 'num' }, num(c.requests)), el('td', { class: `num ${c.refused ? 'warn' : ''}` }, num(c.refused)),
        el('td', {}, ago(c.first_s)), el('td', {}, ago(c.seen_s)), el('td', {}, c.banned_s ? pill(`${dur(c.banned_s)} left`, 'bad') : ''),
        el('td', {}, c.banned_s ? el('button', { class: 'small', onclick: (e) => act(e.target, () => post('unban', { key: c.key }), 'Ban lifted').then(refreshNow) }, 'Unban') : ''))), { bare: true, empty: 'No clients in the last 10 minutes.' })),
    card('Most asked-about unmonitored stations', el('p', { class: 'small muted' }, 'Candidates for pinning.'),
      table(['Station', { label: 'Asked', num: true }, 'Last', ''], d.wanted.map((w) => el('tr', {},
        el('td', {}, stationLink(w.uuid, w.name), ' ', modePill(w.mode), w.monitored ? [' ', pill('monitored now', 'ok')] : null), el('td', { class: 'num' }, num(w.count)), el('td', {}, ago(w.last_ago_s)),
        el('td', {}, !w.monitored && w.mode !== 'pin' ? el('button', { class: 'small', onclick: (e) => act(e.target, () => post(`stations/${w.uuid}/mode`, { mode: 'pin' }), 'Pinned').then(refreshNow) }, 'Pin') : ''))), { bare: true, empty: 'Nobody asked about one yet.' })));
} };

views.controls = { every: 0, title: 'Controls', async render(root) {
  const [d, t] = await Promise.all([api('controls'), api('titles')]);
  const b = d.budget;
  const budgetIn = el('input', { type: 'number', min: 0, step: 100, value: b.effective, style: 'width:9em' });
  const uuidRow = (mode, label) => {
    const i = el('input', { type: 'text', placeholder: 'Station uuid', style: 'min-width:22em' });
    return el('div', { class: 'toolbar' }, i, el('button', { onclick: (e) => act(e.target, () => post(`stations/${i.value.trim()}/mode`, { mode }), 'Saved').then((r) => r && refreshNow()) }, label));
  };
  const list = (items, btnLabel) => (items.length ? table(['Station', ''], items.map((x) => el('tr', {}, el('td', {}, stationLink(x.uuid, x.name), el('div', { class: 'small muted mono' }, x.uuid)),
    el('td', {}, el('button', { class: 'small', onclick: (e) => act(e.target, () => post(`stations/${x.uuid}/mode`, { mode: 'none' }), 'Removed').then(refreshNow) }, btnLabel)))), { bare: true }) : el('p', { class: 'muted' }, 'None.'));
  root.replaceChildren(el('h1', {}, 'Controls'),
    el('div', { class: 'grid wide' },
      card('Check budget', el('p', { class: 'small muted' }, 'Expected stream checks per hour that monitoring may use (0 = no limit). Candidates are monitored in rank order while they fit. Saved in the database; survives restarts.'),
        kv([['Effective', `${num(b.effective)}/h`], ['From config', `${num(b.config)}/h`], ['Override', b.override === null ? 'none' : `${num(b.override)}/h`], ['Expected now', `${num(b.expected)}/h`]]),
        el('div', { class: 'toolbar', style: 'margin-top:.8em' }, budgetIn,
          el('button', { class: 'primary', onclick: (e) => act(e.target, () => post('budget', { value: Number(budgetIn.value) }), 'Budget saved').then(refreshNow) }, 'Set'),
          el('button', { disabled: b.override === null, onclick: (e) => act(e.target, () => post('budget', { value: null }), 'Back to config').then(refreshNow) }, 'Use config value'))),
      card('Top list', el('p', { class: 'small muted' }, 'Radio Browser\'s most clicked stations are refreshed daily. Refresh now to pick up changes sooner.'),
        el('button', { onclick: (e) => act(e.target, () => post('refresh-top'), 'Refresh started; see the logs') }, 'Refresh the top list now'))),
    el('div', { class: 'grid wide' },
      card('Pinned (always monitored)', el('p', { class: 'small muted' }, 'Monitored whatever their rank and the budget, never dropped. Any Radio Browser station can be pinned.'), uuidRow('pin', 'Pin'), list(d.pinned, 'Unpin')),
      card('Excluded (never monitored)', uuidRow('exclude', 'Exclude'), list(d.excluded, 'Include'))),
    el('div', { class: 'section' }, blocklistCard(t.builtin, t.custom, refreshNow)),
    card('Configuration (environment, secrets hidden)', el('pre', {}, d.config)));
} };

let logTab = 'logs';
const logFilter = { level: 'INFO', q: '' };
views.logs = { every: 5, title: 'Logs', async render(root, first, _arg, params) {
  if (first) {
    if (params.get('tab') === 'events') logTab = 'events';
    const set = (k) => (e) => { logFilter[k] = e.target.value; refreshNow(); };
    root.replaceChildren(el('h1', {}, 'Logs and events'),
      el('div', { class: 'tabs' },
        el('button', { id: 'tab-logs', onclick: () => { logTab = 'logs'; refreshNow(); } }, 'Logs'),
        el('button', { id: 'tab-events', onclick: () => { logTab = 'events'; refreshNow(); } }, 'Station events')),
      el('div', { class: 'toolbar', id: 'log-tools' },
        el('select', { onchange: set('level') }, ['ERROR', 'WARN', 'INFO'].map((l) => el('option', { value: l, selected: l === logFilter.level }, `${l} and up`))),
        el('input', { type: 'search', placeholder: 'Filter…', value: logFilter.q, oninput: set('q') }),
        el('span', { class: 'small muted' }, 'The latest 1000 lines from info up, since the last start. Refreshes every 5 s.')),
      el('div', { id: 'log-body' }));
  }
  root.querySelector('#tab-logs').classList.toggle('active', logTab === 'logs');
  root.querySelector('#tab-events').classList.toggle('active', logTab === 'events');
  root.querySelector('#log-tools').hidden = logTab !== 'logs';
  const body = root.querySelector('#log-body');
  if (logTab === 'events') {
    const d = await api('events');
    body.replaceChildren(el('div', { class: 'table-wrap' }, eventsTable(d.events, true)));
    return;
  }
  const d = await api(`logs?level=${logFilter.level}&q=${encodeURIComponent(logFilter.q)}`);
  body.replaceChildren(table(['Time', 'Level', 'Target', 'Message'], d.lines.map((l) => el('tr', {},
    el('td', { style: 'white-space:nowrap' }, time(l.at)), el('td', { class: `level-${l.level}` }, l.level), el('td', { class: 'muted small' }, l.target), el('td', { class: 'mono wrap' }, l.message))), { empty: 'No lines match.' }));
} };

// ---------- router ----------

const nav = [['overview', '#/', 'Overview'], ['stations', '#/stations', 'Stations'], ['titles', '#/titles', 'Titles'], ['traffic', '#/traffic', 'Traffic'], ['controls', '#/controls', 'Controls'], ['logs', '#/logs', 'Logs']];
let current = null;

function parseHash() {
  const [path, query] = location.hash.replace(/^#/, '').split('?');
  const parts = path.split('/').filter(Boolean);
  const name = parts[0] || 'overview';
  return { name: views[name] ? name : 'overview', arg: parts[1], params: new URLSearchParams(query || '') };
}

async function show() {
  if (current) clearInterval(current.timer);
  const { name, arg, params } = parseHash();
  const view = views[name];
  for (const a of document.querySelectorAll('#nav a')) a.classList.toggle('active', a.dataset.view === (name === 'station' ? 'stations' : name));
  const root = el('div');
  document.getElementById('main').replaceChildren(root);
  const me = { name, root, timer: null, busy: false };
  current = me;
  const run = async (first) => {
    if (me.busy || current !== me) return;
    me.busy = true;
    try { await view.render(root, first, arg, params); } catch (e) {
      if (first) root.replaceChildren(el('p', { class: 'bad' }, e.message)); else toast(e.message, true);
    } finally { me.busy = false; }
  };
  me.run = run;
  document.title = `${view.title} · Radio API admin`;
  await run(true);
  if (view.every) me.timer = setInterval(() => { if (!document.hidden) run(false); }, view.every * 1000);
}

function refreshNow() { if (current && current.run) current.run(false); }

async function start() {
  const navEl = document.getElementById('nav');
  for (const [v, href, label] of nav) navEl.append(el('a', { href, 'data-view': v }, label));
  try {
    const me = await api('me');
    csrf = me.csrf;
    document.getElementById('who').textContent = `${me.email} · v${me.version}`;
  } catch (e) { document.getElementById('main').replaceChildren(el('p', { class: 'bad' }, e.message)); return; }
  document.getElementById('logout').addEventListener('click', async () => {
    await fetch('/admin/logout', { method: 'POST', headers: { 'x-csrf': csrf }, credentials: 'same-origin' });
    location.href = '/admin';
  });
  window.addEventListener('hashchange', show);
  show();
}

start();
