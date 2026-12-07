import { label, formatBytes, relativeTime, dateTime, sentence, episodeCode, mediaLabel, timeOf, fractionOf } from './format.js';
import { $, h, icon } from './dom.js';
import { Motion } from './motion.js';
import { act, skeleton } from './components.js';
import { link } from './link.js';
import { data, views, itemsOf, currentView } from './store.js';
import { plexError, indexerReports, indexerStates } from './sources.js';
import { GROUPS } from './jobs.js';
import { requestHref } from './titles.js';

// Overview: an operational dashboard. Services and transfers at a glance,
// what needs the owner, what comes out in the next days and what happened
// lately. Every row links to the page where it is acted on.
//
// The status, sources and statistics are pushed topics; the rest is read
// here, every half minute while the page is on screen:
//   /api/transfers/rows?limit=1    counts, speeds, tracker errors, stalled
//   /api/activity?view=attention   what holds requests back, by group
//   /api/activity?view=arrived     the latest imports
//   /api/activity?view=progress    what is on its way
//   /api/upcoming                  films and followed episodes, by day
//   /api/cross-seed/discovery      cross-seeds added lately
//   /api/library/titles?limit=1    free space of the library's disks

const REFRESH = 30_000;
// The activity lists are read again at most every ten seconds by the service.
const ACTIVITY_FRESH = 10_500;
const DAYS = 14;
const FEED = 10;

const pulled = { transfers: null, attention: null, arrived: null, progress: null, upcoming: null, crossSeed: null, library: null };
const errors = {};
const reading = { at: 0, busy: false, timer: 0, sequence: null };
/** Names of cross-seeded transfers, read once each: id -> name, or null when gone. */
const names = new Map();

const count = (n) => (Number.isFinite(Number(n)) ? Number(n).toLocaleString() : '–');
const plural = (n, one, many = `${one}s`) => `${count(n)} ${Number(n) === 1 ? one : many}`;
const pad = (n) => String(n).padStart(2, '0');
/** A local calendar day as YYYY-MM-DD. */
const dayOf = (date) => `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`;

/** Paints `el` again only when what it shows changed, so a push does not
    rebuild the page nor drop a button being pressed. */
function paint(el, value, build) {
  const signature = JSON.stringify(value);
  if (el.dataset.signature === signature) return;
  el.dataset.signature = signature;
  el.replaceChildren(...[build()].flat(Infinity).filter(Boolean));
}

const loading = (el, lines = 3) => { if (!el.dataset.signature && !el.querySelector('.loading')) el.replaceChildren(skeleton('lines', lines)); };

/** One row of a list: a state dot, a name, a value; a link when it has somewhere to go. */
function row({ name, value, tone = '', href, note, extra }) {
  const body = [h('span', { class: 'ov-dot', dataset: { tone } }), h('span', { class: 'ov-name' }, name),
    h('span', { class: 'ov-value', dataset: { tone } }, value)];
  const main = href ? h('a', { class: 'ov-row-main', href, title: note || null }, body) : h('div', { class: 'ov-row-main', title: note || null }, body);
  return h('li', { class: 'ov-row' }, main, extra ?? null);
}

// ----------------------------------------------------------- reading --
async function read() {
  if (reading.busy) return;
  reading.busy = true;
  clearTimeout(reading.timer);
  reading.timer = 0;
  reading.sequence = data.get('jobs')?.data?.sequence ?? null;
  const calls = {
    transfers: '/api/transfers/rows?limit=1',
    attention: '/api/activity?view=attention&limit=1',
    arrived: `/api/activity?view=arrived&limit=${FEED}`,
    progress: '/api/activity?view=progress&limit=4',
    upcoming: `/api/upcoming?from=${dayOf(new Date())}&days=${DAYS}`,
    crossSeed: '/api/cross-seed/discovery',
    library: '/api/library/titles?limit=1',
  };
  const answers = await Promise.allSettled(Object.values(calls).map((path) => link.call('GET', path)));
  Object.keys(calls).forEach((key, i) => {
    const answer = answers[i];
    if (answer.status === 'fulfilled') { pulled[key] = answer.value; delete errors[key]; } else errors[key] = answer.reason?.message ?? 'Unavailable';
  });
  reading.at = Date.now();
  reading.busy = false;
  if (currentView() !== 'dashboard') return;
  views.dashboard.render();
  reading.timer = setTimeout(() => { reading.timer = 0; if (currentView() === 'dashboard') read(); }, REFRESH);
}

/** Reads again when the last reading is old, or once the jobs changed and
    the service may have new lists. */
function readIfDue() {
  if (reading.busy) return;
  const age = Date.now() - reading.at;
  const sequence = data.get('jobs')?.data?.sequence ?? null;
  if (age > REFRESH || (sequence !== reading.sequence && age > ACTIVITY_FRESH)) read();
  // Back on the page before the next reading was due: wait for it.
  else if (!reading.timer) reading.timer = setTimeout(() => { reading.timer = 0; if (currentView() === 'dashboard') read(); }, REFRESH - age);
}

views.dashboard = {
  render() {
    readIfDue();
    paintServices();
    paintTransfers();
    paintAttention();
    paintUpcoming();
    paintRecent();
  },
  leave() {
    clearTimeout(reading.timer);
    reading.timer = 0;
  },
};

// ---------------------------------------------------------- services --
const VPN_STATES = {
  protected: ['Protected', 'ok'], connecting: ['Connecting', 'warn'], reconnecting: ['Reconnecting', 'warn'],
  disabled: ['Off', ''], blocked: ['Blocked', 'bad'], error: ['Error', 'bad'], external: ['Not managed here', 'warn'],
};

function vpnRow(status) {
  const vpn = status.vpn ?? {};
  const [state, tone] = VPN_STATES[vpn.state] ?? [sentence(vpn.state) || 'Unknown', 'warn'];
  const port = vpn.forwarding === 'active' && vpn.forwarded_port ? `port ${vpn.forwarded_port}`
    : vpn.forwarding === 'acquiring' ? 'asking for a port' : null;
  // With several profiles, the one in use.
  const profile = itemsOf(vpn.profiles).length > 1 ? vpn.active_profile : null;
  return { name: 'VPN', value: [state, port, profile].filter(Boolean).join(' · '), tone, href: '#settings/vpn' };
}

function indexerRow() {
  if (!data.get('indexers')) return { name: 'Indexers', value: '…', href: '#settings/indexers' };
  // The same health as Settings: failing, then degraded, counts against working.
  const enabled = indexerStates().filter(({ health }) => health.state !== 'off');
  if (!enabled.length) return { name: 'Indexers', value: 'None set up', tone: 'warn', href: '#settings/indexers' };
  const inState = (state) => enabled.filter(({ health }) => health.state === state);
  const [broken, slowed] = [inState('failing'), inState('degraded')];
  const first = broken[0] ?? slowed[0];
  return {
    name: 'Indexers', value: `${enabled.length - broken.length - slowed.length} of ${enabled.length} working`,
    tone: broken.length ? 'bad' : slowed.length ? 'warn' : 'ok', href: '#settings/indexers',
    note: first ? `${first.report.name ?? first.report.id}: ${first.health.text}` : '',
  };
}

function feedsRow() {
  const feeds = itemsOf(data.get('feeds')?.data?.sources).filter((f) => f.active !== false);
  if (!feeds.length) return null;
  const failing = feeds.filter((f) => Number(f.consecutive_failures) > 0);
  return {
    name: 'Feeds', value: failing.length ? `${failing.length} of ${feeds.length} failing` : `${feeds.length} read`,
    tone: failing.length ? 'warn' : 'ok', href: '#settings/indexers', note: failing.map((f) => f.name ?? f.id).join(', '),
  };
}

function ircRow() {
  const sources = itemsOf(data.get('irc')?.data?.sources).filter((s) => s.enabled !== false);
  if (!sources.length) return null;
  const problems = sources.filter((s) => s.health?.reason || s.health?.last_error);
  const connected = sources.filter((s) => s.health?.phase === 'connected' && !problems.includes(s));
  const first = problems[0];
  return {
    name: 'IRC', value: `${connected.length} of ${sources.length} connected`,
    tone: problems.length ? 'bad' : connected.length === sources.length ? 'ok' : 'warn', href: '#settings/indexers',
    note: first ? `${first.id}: ${first.health.reason ?? sentence(first.health.last_error)}` : '',
  };
}

function plexRow(status) {
  const stats = data.get('stats')?.data;
  const plex = data.get('requesters')?.data?.plex;
  const error = status.last_sync_error ?? stats?.plex_error ?? plex?.error;
  if (error) return { name: 'Plex', value: plexError(error), tone: 'bad', href: '#settings/services' };
  const synced = Number(status.last_sync_at) || null;
  if (!plex?.connected && !stats?.plex) return { name: 'Plex', value: 'Not connected', href: '#settings/services' };
  return { name: 'Plex', value: synced ? `Watchlist read ${relativeTime(synced)}` : 'Connected', tone: 'ok', href: '#settings/services' };
}

function storageRow(status) {
  const blocked = status.storage_blocked;
  if (blocked) {
    return { name: 'Storage', value: `${sentence(blocked.root)} not answering`, tone: 'bad', href: '#storage',
      note: `File system calls on the ${blocked.root} are not returning: the volume may be unresponsive, or the system may be waiting for a privacy permission for Mynou.` };
  }
  const downloads = Number(pulled.transfers?.free_bytes);
  const library = pulled.library?.free_bytes ?? {};
  const movies = Number(library.movies);
  const series = Number(library.series);
  const parts = [];
  if (Number.isFinite(downloads) && pulled.transfers?.free_bytes != null) parts.push(['Downloads', downloads]);
  if (library.movies != null && library.series != null && movies === series) parts.push(['Library', movies]);
  else {
    if (library.movies != null) parts.push(['Films', movies]);
    if (library.series != null) parts.push(['Series', series]);
  }
  if (!parts.length) return { name: 'Storage', value: '…', href: '#storage' };
  // Room for a few releases only: worth a look before downloads wait.
  const low = parts.some(([, bytes]) => bytes < 10 * 1024 ** 3);
  return { name: 'Storage', value: parts.map(([where, bytes]) => `${where} ${formatBytes(bytes)}`.replaceAll(' ', '\u00a0')).join(' · '), tone: low ? 'warn' : 'ok', href: '#storage', note: 'Free space' };
}

function updateRow(status) {
  const update = status.update ?? {};
  const version = update.version ?? status.version;
  if (update.staged) {
    const install = h('button', { type: 'button', class: 'ov-action', onclick: (e) => act(e.currentTarget, () => link.call('POST', '/api/update/install', {}), 'Installing the update; Mynou restarts') }, 'Install');
    return { name: 'Mynou', value: `${update.staged} ready to install`, tone: 'accent', href: '#settings/about', extra: install,
      note: 'It installs when Mynou is idle; your data is backed up first.' };
  }
  if (update.error) return { name: 'Mynou', value: `${version} · update check failed`, tone: 'warn', href: '#settings/about', note: update.error };
  if (update.latest && update.latest !== version) return { name: 'Mynou', value: `${version} · ${update.latest} available`, tone: 'warn', href: '#settings/about' };
  return { name: 'Mynou', value: version ? `${version} · up to date` : '…', tone: version ? 'ok' : '', href: '#settings/about' };
}

function paintServices() {
  const el = $('#ov-services');
  const status = data.get('status')?.data;
  if (!status) { loading(el, 5); return; }
  const rows = [vpnRow(status), indexerRow(), feedsRow(), ircRow(), plexRow(status), storageRow(status), updateRow(status)].filter(Boolean);
  // The install button is the only live control: the signature leaves it out.
  paint(el, rows.map(({ extra, ...rest }) => ({ ...rest, extra: Boolean(extra) })), () => rows.map(row));
}

// --------------------------------------------------------- transfers --
const STATE_WORDS = [['downloading', 'downloading'], ['seeding', 'seeding'], ['queued', 'queued'], ['checking', 'checking'], ['paused', 'paused'], ['finished', 'finished']];

function paintTransfers() {
  const el = $('#ov-transfers');
  const table = pulled.transfers;
  if (!table) {
    if (errors.transfers) paint(el, errors.transfers, () => h('p', { class: 'ov-empty' }, errors.transfers));
    else loading(el, 4);
    return;
  }
  const counts = table.counts ?? {};
  const total = Number(table.total) || 0;
  const states = STATE_WORDS.filter(([key]) => Number(counts[key]));
  const problems = [
    { name: 'Tracker errors', n: table.tracker_errors, tone: 'bad', href: '#transfers/tracker=!error', note: 'A tracker refuses or does not answer: the transfers it serves may be unregistered.' },
    { name: 'Failed', n: counts.errored, tone: 'bad', href: '#transfers/state=errored', note: 'Transfers in error, those a tracker refuses included.' },
    { name: 'Stalled', n: table.stalled, tone: 'warn', href: '#transfers/state=downloading', note: 'Downloading, but receiving nothing for now.' },
  ];
  const speeds = [Math.round((Number(table.down_bps) || 0) / 1024), Math.round((Number(table.up_bps) || 0) / 1024)];
  paint(el, [total, counts, problems.map((p) => p.n), speeds, table.truncated], () => [
    h('div', { class: 'ov-figures' },
      h('a', { class: 'ov-total', href: '#transfers' }, h('strong', { class: 'ov-figure' }, count(total)), h('span', {}, total === 1 ? 'transfer' : 'transfers')),
      h('span', { class: 'ov-rate', title: 'Download speed' }, icon('down'), h('span', { class: 'ov-figure-small' }, `${formatBytes(table.down_bps)}/s`)),
      h('span', { class: 'ov-rate', title: 'Upload speed' }, icon('up'), h('span', { class: 'ov-figure-small' }, `${formatBytes(table.up_bps)}/s`))),
    h('p', { class: 'ov-states' }, states.length
      ? states.flatMap(([key, word], i) => [i ? ' · ' : null, h('a', { href: `#transfers/state=${key}` }, `${count(counts[key])} ${word}`)])
      : 'No transfer yet', table.truncated ? ' · only the first ones are counted' : null),
    h('ul', { class: 'ov-list' }, problems.map(({ name, n, tone, href, note }) =>
      row({ name, value: count(n ?? 0), tone: Number(n) ? tone : '', href, note }))),
  ]);
  // A figure that moved rises into place.
  const figure = $('.ov-figure', el);
  if (figure && el.dataset.total !== undefined && el.dataset.total !== String(total)) Motion.tick(figure);
  el.dataset.total = String(total);
}

// --------------------------------------------------------- attention --
function paintAttention() {
  const el = $('#ov-attention');
  const status = data.get('status')?.data;
  const answer = pulled.attention;
  if (!status || (!answer && !errors.attention)) { loading(el, 4); return; }
  const system = [
    status.stopped && { name: 'The service is stopping', tone: 'bad', href: '#logs' },
    status.storage_blocked && { name: `The ${status.storage_blocked.root} is not answering`, tone: 'bad', href: '#storage' },
    status.maintenance_error && { name: `Maintenance: ${status.maintenance_error}`, tone: 'bad', href: '#logs/warn' },
    status.downloads_enabled === false && { name: 'Downloads are off: requests wait', tone: 'warn', href: '#settings/downloads' },
    status.earlier_kept && { name: String(status.earlier_kept), tone: 'warn', href: '#storage' },
    errors.attention && { name: 'The lists could not be read', note: errors.attention, tone: 'warn', href: '#jobs' },
  ].filter(Boolean).map((item) => ({ ...item, value: '' }));
  const groups = itemsOf(answer?.groups).filter((g) => Number(g.count)).map(({ group, count: n }) => {
    const [name, tone, note] = GROUPS[group] ?? [sentence(group), 'warn', ''];
    return { name, value: count(n), tone, note, href: '#jobs' };
  });
  const rows = [...system, ...groups];
  paint(el, rows, () => (rows.length ? rows.map(row)
    : h('li', { class: 'ov-empty ov-calm' }, icon('check'), 'Nothing needs you: every request is on its way or in your library.')));
}

// ---------------------------------------------------------- upcoming --
const weekday = new Intl.DateTimeFormat(undefined, { weekday: 'short', day: 'numeric', month: 'short', timeZone: 'UTC' });
const dayLabel = (date, today) => {
  const days = Math.round((Date.parse(date) - Date.parse(today)) / 86_400_000);
  return days === 0 ? 'Today' : days === 1 ? 'Tomorrow' : weekday.format(Date.parse(date));
};

function upcomingItem(item) {
  const film = item.kind === 'movie';
  const request = film ? { kind: 'movie', tmdb_id: item.tmdb_id } : { kind: 'episode', tmdb_id: item.tmdb_id, season: item.season, episode: item.episode };
  const href = requestHref(request) ?? (film ? '#jobs' : '#library');
  const done = item.state === 'ready';
  const code = film ? (Number(item.year) ? String(item.year) : 'Film') : episodeCode(item);
  return h('li', { class: 'ov-release', dataset: { kind: film ? 'film' : 'episode', state: done ? 'ready' : '' } },
    h('a', { href, title: [item.title, film ? 'Film' : `${episodeCode(item)}${item.episode_title ? ` · ${item.episode_title}` : ''}`].join(' · ') },
      h('span', { class: 'ov-kind', 'aria-label': film ? 'Film' : 'Episode' }),
      h('span', { class: 'ov-release-title' }, item.title ?? ''),
      h('span', { class: 'ov-release-code' }, code),
      done ? h('span', { class: 'ov-release-done', 'aria-label': 'In your library' }, icon('check')) : null));
}

function paintUpcoming() {
  const el = $('#ov-upcoming');
  const answer = pulled.upcoming;
  if (!answer) {
    if (errors.upcoming) paint(el, errors.upcoming, () => h('li', { class: 'ov-empty' }, errors.upcoming));
    else loading(el, 4);
    return;
  }
  const today = dayOf(new Date());
  const items = itemsOf(answer.items);
  // Today always shows, unless nothing comes out at all.
  const days = new Map(items.length ? [[today, []]] : []);
  for (const item of items) if (item.date >= today) (days.get(item.date) ?? days.set(item.date, []).get(item.date)).push(item);
  const later = Number(answer.films_later) || 0;
  paint(el, [today, items, later, answer.truncated], () => [
    [...days].map(([date, list]) => h('li', { class: 'ov-day', dataset: { today: date === today ? 'yes' : '' } },
      h('time', { class: 'ov-date', dateTime: date }, dayLabel(date, today)),
      list.length ? h('ul', { class: 'ov-releases' }, list.map(upcomingItem)) : h('p', { class: 'ov-none' }, 'Nothing comes out today.'))),
    items.length || later ? null : h('li', { class: 'ov-empty' }, 'No film or followed episode comes out in the next two weeks.'),
    later ? h('li', { class: 'ov-later' }, h('a', { href: '#jobs' }, `${plural(later, 'film')} out later`)) : null,
    answer.truncated ? h('li', { class: 'ov-later' }, 'Only the first 200 are shown.') : null,
  ]);
}

// ------------------------------------------------------------ recent --
const clock = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit' });
const shortDay = new Intl.DateTimeFormat(undefined, { day: 'numeric', month: 'short' });
const when = (ms) => (dayOf(new Date(ms)) === dayOf(new Date()) ? clock.format(ms) : shortDay.format(ms));

/** Names of the cross-seeds shown, read once each from their transfer. */
function nameCrossSeeds(ids) {
  for (const id of ids) {
    if (names.has(id)) continue;
    names.set(id, undefined);
    link.call('GET', `/api/transfers/${encodeURIComponent(id)}`)
      .then((transfer) => names.set(id, transfer?.name ?? null), () => names.set(id, null))
      .finally(() => { if (currentView() === 'dashboard') paintRecent(); });
  }
}

function events() {
  const list = [];
  for (const item of itemsOf(pulled.arrived?.items)) {
    const at = timeOf(item.arrived_at);
    if (at) list.push({ key: `imported:${item.id}`, at, what: item.replacement ? 'Replaced' : item.upgrade_parent ? 'Upgraded' : 'Imported', tone: 'ok', symbol: 'library', title: mediaLabel(item.request), href: requestHref(item.request) ?? '#jobs/arrived' });
  }
  for (const failure of itemsOf(data.get('stats')?.data?.health?.failures)) {
    const at = timeOf(failure.at);
    if (at) list.push({ key: `failed:${failure.id}`, at, what: 'Failed', tone: 'bad', symbol: 'alert', title: mediaLabel(failure.request), note: failure.error, href: '#jobs' });
  }
  const discovery = pulled.crossSeed;
  if (discovery?.enabled) {
    const sources = new Map(indexerReports().map((r) => [r.id, r.name ?? r.id]));
    for (const entry of itemsOf(discovery.added)) {
      const at = timeOf(entry.at);
      if (!at || !entry.candidate_id) continue;
      list.push({ key: `cross-seed:${entry.candidate_id}`, at, what: 'Cross-seed added', tone: 'accent', symbol: 'sync', transfer: entry.candidate_id,
        note: sources.get(entry.indexer) ? `from ${sources.get(entry.indexer)}` : '', href: `#transfers/${encodeURIComponent(entry.candidate_id)}` });
    }
  }
  const shown = list.toSorted((a, b) => b.at - a.at).slice(0, FEED);
  // A cross-seed is named by its transfer, read once and only when shown.
  nameCrossSeeds(shown.filter((entry) => entry.transfer).map((entry) => entry.transfer));
  for (const entry of shown) if (entry.transfer) entry.title = names.get(entry.transfer) ?? 'A transfer';
  return shown;
}

/** What is on its way now, above what happened. */
function moving() {
  return itemsOf(pulled.progress?.items).slice(0, 3).map((item) => {
    const fraction = fractionOf(item.progress);
    const words = item.state === 'downloading' && fraction ? `${label('job', item.state)} · ${Math.round(fraction * 100)}%` : label('job', item.state);
    return { key: `now:${item.id}`, at: 0, what: words, tone: 'accent', symbol: item.state === 'downloading' ? 'down' : 'clock', title: mediaLabel(item.request),
      href: requestHref(item.request) ?? '#jobs/progress' };
  });
}

function eventRow(entry) {
  return h('li', { class: 'ov-event', dataset: { tone: entry.tone } },
    h('a', { href: entry.href, title: entry.note || null },
      entry.at ? h('time', { class: 'ov-when', dateTime: new Date(entry.at).toISOString(), title: dateTime(entry.at / 1000) }, when(entry.at))
        : h('span', { class: 'ov-when ov-now' }, 'Now'),
      h('span', { class: 'ov-event-icon' }, icon(entry.symbol)),
      h('span', { class: 'ov-event-what' }, entry.what),
      h('span', { class: 'ov-event-title' }, entry.title)));
}

function paintRecent() {
  const el = $('#ov-recent');
  if (!pulled.arrived && !pulled.crossSeed && !errors.arrived) { loading(el, 5); paintFetched(); return; }
  const list = [...moving(), ...events()];
  paint(el, [list.map(({ key, what, title, note, at }) => [key, what, title, note, at && when(at)])], () => (list.length ? list.map(eventRow)
    : h('li', { class: 'ov-empty' }, errors.arrived ?? 'Nothing happened lately. Imports, cross-seeds and failures show up here.')));
  paintFetched();
}

// A quiet line under the feed: what Mynou fetched over twelve weeks.
// The SVG namespace comes from the icon template, so no URL lives in this file.
const svg = (tag, attributes = {}) => {
  const el = document.createElementNS($('#icon-template').content.firstElementChild.namespaceURI, tag);
  for (const [key, value] of Object.entries(attributes)) el.setAttribute(key, value);
  return el;
};

function paintFetched() {
  const el = $('#ov-fetched');
  const weeks = itemsOf(data.get('stats')?.data?.history);
  const totals = weeks.map((w) => (Number(w.movie) || 0) + (Number(w.episode) || 0));
  const total = totals.reduce((a, b) => a + b, 0);
  el.hidden = !weeks.length;
  if (!weeks.length) return;
  paint(el, totals, () => {
    const max = Math.max(1, ...totals);
    const chart = svg('svg', { class: 'ov-spark', viewBox: `0 0 ${totals.length * 6} 16`, 'aria-hidden': 'true', preserveAspectRatio: 'none' });
    totals.forEach((n, i) => {
      const height = n ? Math.max(1.5, (n / max) * 16) : 0.75;
      chart.append(svg('rect', { x: i * 6 + 1, y: 16 - height, width: 4, height, rx: 1, class: n ? 'on' : 'off' }));
    });
    return [chart, h('span', {}, `${plural(total, 'film or episode', 'films and episodes')} fetched in 12 weeks`)];
  });
}
