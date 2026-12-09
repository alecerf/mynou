import { formatBytes, relativeTime, sentence, duration } from './format.js';
import { $, h, icon, reconcile } from './dom.js';
import { Motion } from './motion.js';
import { act, skeleton, toast } from './components.js';
import { link } from './link.js';
import { data, views, itemsOf, currentView, currentParam } from './store.js';
import { plexError, indexerStates, ircReports, lastSuccess } from './sources.js';
import { GROUPS } from './jobs.js';
import { logs } from './logs.js';

// Status: whether Mynou runs as it should, and what it writes to its log. One
// page with two tabs: #status, the health, and #status/logs, the log
// (js/logs.js). The health says what needs the owner, how the services, the
// transfers and the sources are doing, and when the work Mynou does in the
// background runs next; every row links to the page where it is acted on.
//
// The status, sources and statistics are pushed topics; the rest is read
// here, every half minute while the health is on screen:
//   /api/transfers/rows?limit=1    counts, speeds, tracker errors, stalled, free space
//   /api/activity?view=attention   what holds requests back, by group
//   /api/library/titles?limit=1    free space of the library's disks
//   /api/schedule                  when each background task runs next

const REFRESH = 30_000;
// The activity lists are read again at most every ten seconds by the service.
const ACTIVITY_FRESH = 10_500;

const pulled = { transfers: null, attention: null, library: null, schedule: null };
const errors = {};
const reading = { at: 0, busy: false, timer: 0, sequence: null };
// Times in words move on by themselves while the health is on screen, even
// when nothing is pushed.
const TICK = 30_000;
const ticking = { timer: 0 };

const count = (n) => (Number.isFinite(Number(n)) ? Number(n).toLocaleString() : '–');
const plural = (n, one, many = `${one}s`) => `${count(n)} ${Number(n) === 1 ? one : many}`;
/** A sentence the service wrote, with its first letter up. */
const capital = (text) => String(text ?? '').replace(/^\p{Ll}/u, (c) => c.toUpperCase());
const tabOf = (param) => (param.split('/')[0] === 'logs' ? 'logs' : 'health');
const healthShown = () => currentView() === 'status' && tabOf(currentParam()) === 'health';

/** Paints `el` again only when what it shows changed, so a push does not
    rebuild the page nor drop a button being pressed. */
function paint(el, value, build) {
  const signature = JSON.stringify(value);
  if (el.dataset.signature === signature) return;
  el.dataset.signature = signature;
  el.replaceChildren(...[build()].flat(Infinity).filter(Boolean));
}

const loading = (el, lines = 3) => { if (!el.dataset.signature && !el.querySelector('.loading')) el.replaceChildren(skeleton('lines', lines)); };

// ------------------------------------------------------------- times --
// The schedule's times are the service's Unix seconds. They are said against
// the service's clock, which the page's may differ from, and kept in the
// rows as they came: a row is drawn again when a time changes, not when the
// words for it do. Those change in place (retime).
const clock = { skew: 0 };
const serviceNow = () => (Date.now() + clock.skew) / 1000;
const scheduleTask = (id) => itemsOf(pulled.schedule?.tasks).find((task) => task.id === id) ?? null;
/** A next time this far past is overdue: the loops come round about once a
    minute, so a task due a little earlier waits for its turn. */
const GRACE = 300;

/** Seconds as a person says them: “under a minute”, “12 min”, “1 h 5 min”,
    then only hours from ten, and days from a day and a half. */
function span(seconds) {
  const m = Math.round(Math.max(0, seconds) / 60);
  if (m < 10 * 60) return duration(seconds);
  return m < 36 * 60 ? `${Math.round(m / 60)} h` : `${Math.round(m / 1440)} days`;
}
/** “in 12 min”, or “12 min ago”, from the service's clock. */
const phrase = (at, form) => (form === 'in' ? `in ${span(at - serviceNow())}` : `${span(serviceNow() - at)} ago`);
/** A time that says itself, kept up to date by `retime`. */
const when = ({ at, form }) => h('time', { datetime: new Date(at * 1000).toISOString(), dataset: { at: String(at), form } }, phrase(at, form));
/** A short phrase of a note, kept on one line: a note breaks between its
    phrases, not inside one. */
const keep = (...parts) => ({ keep: parts });
/** Text, or parts of text, phrases and times. */
const rich = (content) => [content].flat().map((part) => {
  if (part?.keep) return h('span', { class: 'health-keep' }, rich(part.keep));
  return part && typeof part === 'object' ? when(part) : part;
});
const filled = (content) => (Array.isArray(content) ? content.some(Boolean) : Boolean(content));

function retime() {
  for (const el of $('#status-health').querySelectorAll('time[data-at]')) {
    const text = phrase(Number(el.dataset.at), el.dataset.form);
    if (el.textContent !== text) el.textContent = text;
  }
}

/** “every 15 min”, “every hour”, “every 6 h”, “every day”. */
function every(seconds) {
  const s = Number(seconds);
  if (s >= 86_400 && s % 86_400 === 0) return s === 86_400 ? 'every day' : `every ${s / 86_400} days`;
  if (s >= 3_600 && s % 3_600 === 0) return s === 3_600 ? 'every hour' : `every ${s / 3_600} h`;
  if (s >= 3_600) return `every ${span(s)}`;
  if (s % 60 === 0) return s === 60 ? 'every minute' : `every ${s / 60} min`;
  return `every ${s} s`;
}
/** A time of the service as a clock shows it: “14:32”, or with its day when
    it is not today. */
const hourMinute = new Intl.DateTimeFormat(undefined, { hour: '2-digit', minute: '2-digit' });
const dayHourMinute = new Intl.DateTimeFormat(undefined, { weekday: 'short', day: 'numeric', month: 'short', hour: '2-digit', minute: '2-digit' });
function clockTime(at) {
  const date = new Date(at * 1000 - clock.skew);
  return (date.toDateString() === new Date().toDateString() ? hourMinute : dayHourMinute).format(date);
}

/** One row of a list: a state dot, a name, a value, and what it means under
    them; a link when it has somewhere to go. The value and the note are text,
    or parts of text and times. */
function row({ name, value, tone = '', href, note, title, extra, live }) {
  const dot = h('span', { class: 'health-dot', dataset: live ? { tone, live: '' } : { tone } });
  const body = [dot, h('span', { class: 'health-name' }, name),
    h('span', { class: 'health-value', dataset: { tone } }, rich(value)), filled(note) ? h('span', { class: 'health-note' }, rich(note)) : null];
  const main = href ? h('a', { class: 'health-row-main', href, title: title || null }, body) : h('div', { class: 'health-row-main', title: title || null }, body);
  return h('li', { class: 'health-row' }, main, extra ?? null);
}

/** A list of rows: a row is drawn again only when what it shows changed,
    so the others keep their nodes, and their times go on in place. A live
    control, such as the install button, stays out of the signature. */
function paintRows(el, rows) {
  const signature = ({ extra, ...rest }) => JSON.stringify({ ...rest, extra: Boolean(extra) });
  const seen = new Map();
  const keyed = rows.map((r) => {
    const key = String(r.key ?? r.name);
    const n = seen.get(key) ?? 0;
    seen.set(key, n + 1);
    return { r, key: n ? `${key}#${n}` : key };
  });
  const build = ({ r }) => { const li = row(r); li.dataset.signature = signature(r); return li; };
  // What paint() drew there, such as a skeleton, is not a row.
  for (const child of [...el.children]) if (!child.dataset.key) child.remove();
  reconcile(el, keyed, ({ key }) => key, build, (li, item) => {
    const wanted = signature(item.r);
    if (li.dataset.signature === wanted) return;
    const fresh = build(item);
    li.replaceChildren(...fresh.childNodes);
    li.dataset.signature = wanted;
  });
  // Not a signature of paint(): a list painted whole afterwards is.
  el.dataset.signature = 'rows';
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
    library: '/api/library/titles?limit=1',
    schedule: '/api/schedule',
  };
  const answers = await Promise.allSettled(Object.values(calls).map((path) => link.call('GET', path)));
  Object.keys(calls).forEach((key, i) => {
    const answer = answers[i];
    if (answer.status === 'fulfilled') { pulled[key] = answer.value; delete errors[key]; } else errors[key] = answer.reason?.message ?? 'Unavailable';
  });
  // The service's clock, to say its times against: a second of rounding
  // keeps the drawn rows the same from one reading to the next.
  const now = Number(pulled.schedule?.now);
  if (answers[3].status === 'fulfilled' && now) clock.skew = Math.round(now - Date.now() / 1000) * 1000;
  reading.at = Date.now();
  reading.busy = false;
  if (!healthShown()) return;
  renderHealth();
  reading.timer = setTimeout(() => { reading.timer = 0; if (healthShown()) read(); }, REFRESH);
}

/** Reads again when the last reading is old, or once the jobs changed and
    the service may have new lists. */
function readIfDue() {
  if (reading.busy) return;
  const age = Date.now() - reading.at;
  const sequence = data.get('jobs')?.data?.sequence ?? null;
  if (age > REFRESH || (sequence !== reading.sequence && age > ACTIVITY_FRESH)) read();
  // Back on the page before the next reading was due: wait for it.
  else if (!reading.timer) reading.timer = setTimeout(() => { reading.timer = 0; if (healthShown()) read(); }, REFRESH - age);
}

function renderHealth() {
  readIfDue();
  paintAttention();
  paintServices();
  paintTransfers();
  paintSources();
  paintWork();
  retime();
  if (!ticking.timer) ticking.timer = setInterval(() => { if (healthShown()) renderHealth(); else stopTicking(); }, TICK);
}

function stopTicking() {
  clearInterval(ticking.timer);
  ticking.timer = 0;
}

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

// The transfer client inside Mynou, which downloads and seeds.
const CLIENT_STATES = {
  open: ['Running', 'ok'], off: ['Off', ''], opening: ['Opening', 'warn'], failed: ['Failed', 'bad'],
  validating: ['Waiting for startup', 'warn'], waiting_for_vpn: ['Waiting for the VPN', 'warn'], starting: ['Starting', 'warn'],
};

function clientRow(status) {
  const client = status.native_client;
  if (!client) return null;
  const [state, tone] = CLIENT_STATES[client.state] ?? [sentence(client.state) || 'Unknown', 'warn'];
  const reason = client.state === 'failed' && client.reason ? capital(client.reason) : '';
  return { name: 'BitTorrent', value: state, tone, href: '#settings/downloads', note: reason };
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
      title: `File system calls on the ${blocked.root} are not returning: the volume may be unresponsive, or the system may be waiting for a privacy permission for Mynou.` };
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
  return { name: 'Storage', value: parts.map(([where, bytes]) => `${where} ${formatBytes(bytes)}`.replaceAll(' ', ' ')).join(' · '), tone: low ? 'warn' : 'ok', href: '#storage', title: 'Free space' };
}

function updateRow(status) {
  const update = status.update ?? {};
  const version = update.version ?? status.version;
  if (update.staged) {
    const install = h('button', { type: 'button', class: 'health-action', onclick: (e) => act(e.currentTarget, () => link.call('POST', '/api/update/install', {}), 'Installing the update; Mynou restarts') }, 'Install');
    return { name: 'Mynou', value: `${update.staged} ready to install`, tone: 'accent', href: '#settings/about', extra: install,
      title: 'It installs when Mynou is idle; your data is backed up first.' };
  }
  if (update.error) return { name: 'Mynou', value: `${version} · update check failed`, tone: 'warn', href: '#settings/about', title: update.error };
  if (update.latest && update.latest !== version) return { name: 'Mynou', value: `${version} · ${update.latest} available`, tone: 'warn', href: '#settings/about' };
  return { name: 'Mynou', value: version ? `${version} · up to date` : '…', tone: version ? 'ok' : '', href: '#settings/about' };
}

const serviceRows = (status) => [vpnRow(status), clientRow(status), plexRow(status), storageRow(status)].filter(Boolean);

function paintServices() {
  const el = $('#health-services');
  const status = data.get('status')?.data;
  if (!status?.inventory) { loading(el, 5); return; }
  paintRows(el, [...serviceRows(status), updateRow(status)]);
}

// --------------------------------------------------------- transfers --
const STATE_WORDS = [['downloading', 'downloading'], ['seeding', 'seeding'], ['queued', 'queued'], ['checking', 'checking'], ['paused', 'paused'], ['finished', 'finished']];

function paintTransfers() {
  const el = $('#health-transfers');
  paintFetched();
  const table = pulled.transfers;
  if (!table) {
    if (errors.transfers) paint(el, errors.transfers, () => h('p', { class: 'health-empty' }, errors.transfers));
    else loading(el, 4);
    return;
  }
  const counts = table.counts ?? {};
  const total = Number(table.total) || 0;
  const states = STATE_WORDS.filter(([key]) => Number(counts[key]));
  const problems = [
    { name: 'Tracker errors', n: table.tracker_errors, tone: 'bad', href: '#transfers/tracker=!error', title: 'A tracker refuses or does not answer: the transfers it serves may be unregistered.' },
    { name: 'Failed', n: counts.errored, tone: 'bad', href: '#transfers/state=errored', title: 'Transfers in error, those a tracker refuses included.' },
    { name: 'Stalled', n: table.stalled, tone: 'warn', href: '#transfers/state=downloading', title: 'Downloading, but receiving nothing for now.' },
  ];
  const speeds = [Math.round((Number(table.down_bps) || 0) / 1024), Math.round((Number(table.up_bps) || 0) / 1024)];
  paint(el, [total, counts, problems.map((p) => p.n), speeds, table.truncated], () => [
    h('div', { class: 'health-figures' },
      h('a', { class: 'health-total', href: '#transfers' }, h('strong', { class: 'health-figure' }, count(total)), h('span', {}, total === 1 ? 'transfer' : 'transfers')),
      h('span', { class: 'health-rate', title: 'Download speed' }, icon('down'), h('span', {}, `${formatBytes(table.down_bps)}/s`)),
      h('span', { class: 'health-rate', title: 'Upload speed' }, icon('up'), h('span', {}, `${formatBytes(table.up_bps)}/s`))),
    h('p', { class: 'health-states' }, states.length
      ? states.flatMap(([key, word], i) => [i ? ' · ' : null, h('a', { href: `#transfers/state=${key}` }, `${count(counts[key])} ${word}`)])
      : 'No transfer yet', table.truncated ? ' · only the first ones are counted' : null),
    h('ul', { class: 'health-list' }, problems.map(({ name, n, tone, href, title }) =>
      row({ name, value: count(n ?? 0), tone: Number(n) ? tone : '', href, title }))),
  ]);
  // A figure that moved rises into place.
  const figure = $('.health-figure', el);
  if (figure && el.dataset.total !== undefined && el.dataset.total !== String(total)) Motion.tick(figure);
  el.dataset.total = String(total);
}

// A quiet line under the transfers: what Mynou fetched over twelve weeks.
// The SVG namespace comes from the icon template, so no URL lives in this file.
const svg = (tag, attributes = {}) => {
  const el = document.createElementNS($('#icon-template').content.firstElementChild.namespaceURI, tag);
  for (const [key, value] of Object.entries(attributes)) el.setAttribute(key, value);
  return el;
};

function paintFetched() {
  const el = $('#health-fetched');
  const weeks = itemsOf(data.get('stats')?.data?.history);
  const totals = weeks.map((w) => (Number(w.movie) || 0) + (Number(w.episode) || 0));
  const total = totals.reduce((a, b) => a + b, 0);
  el.hidden = !weeks.length;
  if (!weeks.length) return;
  paint(el, totals, () => {
    const max = Math.max(1, ...totals);
    const chart = svg('svg', { class: 'health-spark', viewBox: `0 0 ${totals.length * 6} 16`, 'aria-hidden': 'true', preserveAspectRatio: 'none' });
    totals.forEach((n, i) => {
      const height = n ? Math.max(1.5, (n / max) * 16) : 0.75;
      chart.append(svg('rect', { x: i * 6 + 1, y: 16 - height, width: 4, height, rx: 1, class: n ? 'on' : 'off' }));
    });
    return [chart, h('span', {}, `${plural(total, 'film or episode', 'films and episodes')} fetched in 12 weeks`)];
  });
}

// --------------------------------------------------------- attention --
/** What stops Mynou itself, from the pushed status. */
function systemRows(status) {
  const startup = status.startup ?? {};
  return [
    status.stopped && { name: 'The service is stopping', tone: 'bad', href: '#status/logs' },
    startup.state === 'failed' && { name: `Startup failed${startup.error ? `: ${startup.error}` : ''}`, tone: 'bad', href: '#status/logs/error' },
    status.storage_blocked && { name: `The ${status.storage_blocked.root} is not answering`, tone: 'bad', href: '#storage' },
    status.maintenance_error && { name: `Maintenance: ${status.maintenance_error}`, tone: 'bad', href: '#status/logs/warn' },
    status.downloads_enabled === false && { name: 'Downloads are off: requests wait', tone: 'warn', href: '#settings/downloads' },
    status.earlier_kept && { name: String(status.earlier_kept), tone: 'warn', href: '#storage' },
  ].filter(Boolean).map((item) => ({ ...item, value: '' }));
}

function paintAttention() {
  const el = $('#health-attention');
  const status = data.get('status')?.data;
  const answer = pulled.attention;
  if (!status?.inventory || (!answer && !errors.attention)) { loading(el, 4); return; }
  const lists = errors.attention ? [{ name: 'The lists could not be read', title: errors.attention, tone: 'warn', href: '#jobs', value: '' }] : [];
  const groups = itemsOf(answer?.groups).filter((g) => Number(g.count)).map(({ group, count: n }) => {
    const [name, tone, title] = GROUPS[group] ?? [sentence(group), 'warn', ''];
    return { name, value: count(n), tone, title, href: '#jobs' };
  });
  const rows = [...systemRows(status), ...lists, ...groups];
  paint(el, rows, () => (rows.length ? rows.map(row)
    : h('li', { class: 'health-empty health-calm' }, icon('check'), 'Nothing needs you: every request is on its way or in your library.')));
}

// ----------------------------------------------------------- sources --
/** One source of a task of the schedule, by its ID. */
const scheduled = (task, id) => itemsOf(scheduleTask(task)?.sources).find((source) => source.id === id) ?? null;

/** When a source that failed tries again, while that is ahead. */
function retry(source, words) {
  const at = Number(source?.next_run_at);
  return source?.state === 'backoff' && at > serviceNow() ? keep(`${words} `, { at, form: 'in' }) : null;
}

/** What a source's feeds do on their own, for the row's tooltip. */
function readings(feed, cross) {
  const next = (source) => (Number(source.next_run_at) ? `, next at ${clockTime(Number(source.next_run_at))}` : '');
  return [
    feed && feed.state !== 'off' && `Feed read ${every(feed.interval_secs)}${next(feed)}`,
    cross && cross.state !== 'off' && `cross-seed feed read ${every(cross.interval_secs)}${next(cross)}`,
  ].filter(Boolean).join('; ');
}

/** Each indexer in the order of the settings, then each IRC channel. A
    source that failed says when it tries again. */
function sourceRows() {
  const indexers = indexerStates().filter(({ health }) => health.state !== 'off').map(({ report, feed, health }) => {
    const last = lastSuccess(report, feed);
    const watched = scheduled('feeds', report.id);
    const cross = scheduled('cross_seed', report.id);
    const tooltip = [last ? `Last answered ${relativeTime(last)}` : 'Never answered yet', readings(watched, cross)].filter(Boolean).join('. ');
    return { name: report.name ?? report.id, value: health.text, tone: health.tone, href: '#settings/indexers',
      note: retry(watched, 'Feed read again') ?? retry(cross, 'Cross-seed feed read again'), title: tooltip };
  });
  const irc = ircReports().filter((s) => s.enabled !== false).map((source) => {
    const health = source.health ?? {};
    const problem = health.reason ?? (health.last_error ? sentence(health.last_error) : '');
    const connected = health.phase === 'connected';
    return { name: `IRC · ${source.id}`, value: problem || (connected ? 'Connected' : sentence(health.phase) || 'Not connected'),
      tone: problem ? 'bad' : connected ? 'ok' : 'warn', href: '#settings/indexers', note: retry(scheduled('irc', source.id), 'Connects again') };
  });
  return [...indexers, ...irc];
}

function paintSources() {
  const el = $('#health-sources');
  const meta = $('#health-sources-meta');
  if (!data.get('indexers')) { loading(el, 4); meta.textContent = ''; return; }
  const enabled = indexerStates().filter(({ health }) => health.state !== 'off');
  const working = enabled.filter(({ health }) => !['failing', 'degraded'].includes(health.state)).length;
  meta.textContent = enabled.length ? `${working} of ${enabled.length} working` : '';
  const rows = sourceRows();
  if (!rows.length) {
    paint(el, 'none', () => h('li', { class: 'health-empty' }, 'No indexer is set up: Mynou has nowhere to look for releases. ',
      h('a', { href: '#settings/indexers' }, 'Add one')));
    return;
  }
  paintRows(el, rows);
}

// -------------------------------------------------------------- work --
// What Mynou does on its own: each task of /api/schedule, with its next run,
// how often it runs and when it last did, beside the queue status counts for
// it. A queue that stalled says so first. Without a schedule, the queues of
// /api/status alone, as they are pushed.
const WORK = [
  { key: 'requests', task: 'requests', unit: 'jobs', label: 'Requests', what: 'Searching, downloading and importing each request' },
  { key: 'transfers', task: 'transfers', unit: 'transfers', label: 'Transfers', what: 'Following the transfers that are not finished' },
  { key: 'feeds', task: 'feeds', unit: 'feeds', label: 'Indexer feeds', what: 'Reading what the indexers announce in their feeds' },
  { key: 'cross_seed', task: 'cross_seed', label: 'Cross-seed feeds', what: 'Reading the indexers’ feeds for releases you already have, to seed them too' },
  { key: 'wanted', task: 'wanted', label: 'Wanted titles', each: 'title',
    what: 'Searching again for the titles that had no release yet. Films not out yet are checked with TMDB every week' },
  { key: 'series', task: 'series', unit: 'series', label: 'Followed series', each: 'series', what: 'Reading the episode lists of the series you follow, to ask for the new episodes' },
  { key: 'watchlists', task: 'watchlists', unit: 'requesters', label: 'Watchlists', what: 'Turning what is added to a watchlist into requests' },
  { key: 'library', task: 'library', unit: 'library', label: 'Library upgrades', each: 'title', what: 'Looking for better versions of what is in your library' },
  { key: 'announces', unit: 'irc', label: 'IRC announces', what: 'Matching releases announced on IRC to requests' },
  { key: 'cross_seed_scan', task: 'cross_seed_scan', label: 'Cross-seed folder scan', what: 'Looking through your cross-seed folders for files to seed' },
  { key: 'season_folders', task: 'season_folders', label: 'Season folders', what: 'Renaming the season folders named unlike the others of their series' },
  { key: 'update', task: 'update', label: 'Update check', what: 'Looking for a new version of Mynou' },
];
// IRC connections show with each channel under Sources.
const ELSEWHERE = new Set(['irc']);
const UNIT_STATES = {
  ready: ['Running', 'ok'], stalled: ['Stalled', 'bad'], disabled: ['Off', ''], busy: ['Busy', ''],
  unavailable: ['Unavailable', 'bad'], not_started: ['Not started', ''],
};
const whole = (value) => (value == null || value === '' ? null : Number(value));
/** How long ago, said briefly: “under a minute ago”, “3 min ago”. */
const ago = (seconds) => `${duration(seconds)} ago`;
/** What waits in a queue that runs, in words. */
function waiting(entry, unit) {
  const due = unit?.state === 'ready' ? whole(unit.due) : null;
  return due ? `${count(due)} ${entry.key === 'transfers' ? 'unfinished' : 'waiting'}` : null;
}
/** How long ago a queue with work waiting last moved, when that is late:
    passes are recorded once a checkpoint at most, so three behind is. */
function late(unit) {
  const pass = whole(unit?.last_completed_pass_age_secs);
  const checkpoint = whole(unit?.freshness_checkpoint_secs);
  return unit?.state === 'ready' && whole(unit.due) && checkpoint && pass != null && pass > 3 * checkpoint ? pass : null;
}

/** A queue of /api/status alone: what waits in it, and its last pass when
    that is late; why it is off, stalled or unavailable under it. */
function unitRow(entry, unit) {
  const { label, what = '' } = entry;
  let [value, tone] = UNIT_STATES[unit.state] ?? [sentence(unit.state) || 'Unknown', 'warn'];
  const pass = whole(unit.last_completed_pass_age_secs);
  if (unit.state === 'ready') {
    value = waiting(entry, unit) ?? 'Nothing waiting';
    if (late(unit) != null) {
      value += ` · last pass ${ago(pass)}`;
      tone = 'warn';
    }
  }
  const note = unit.state === 'ready' ? '' : capital(unit.reason ?? unit.error ?? (unit.state === 'busy' ? 'A long operation holds its store; it answers again once that is done.' : ''));
  return { key: entry.key, name: label, value, tone, note, title: [what, pass != null ? `Last pass ${ago(pass)}` : ''].filter(Boolean).join('. ') };
}

/** A task of the schedule: when it runs next as its value, how often it runs
    and when it last did under it, with what waits in its queue. `phase`
    says whether its next time is ahead, due or overdue, so that the row is
    drawn again when that changes. */
function taskRow(entry, task, unit) {
  const next = Number(task.next_run_at) || null;
  const last = Number(task.last_run_at) || null;
  const reason = task.reason ? capital(task.reason) : null;
  const queue = waiting(entry, unit);
  const often = task.interval_secs ? keep(entry.each ? `Each ${entry.each} ${every(task.interval_secs)}` : capital(every(task.interval_secs))) : null;
  const ran = last ? keep(task.last_outcome === 'failed' ? 'last failed ' : 'last ', { at: last, form: 'ago' }) : null;
  const behind = next ? serviceNow() - next : 0;
  let phase = '';
  let value;
  let tone = 'ok';
  let note = [often, ran, queue && keep(queue)];
  switch (task.state) {
    case 'running':
      value = 'Running now';
      break;
    case 'continuous':
      value = queue ?? 'Nothing waiting';
      note = ['Always on'];
      // A queue that should move all the time and did not.
      if (late(unit) != null) [tone, note] = ['warn', [`Always on · last pass ${ago(late(unit))}`]];
      break;
    case 'idle':
      value = 'Nothing waiting';
      note = [reason, often, ran];
      break;
    case 'waiting':
      [value, tone, note] = ['Waiting', 'warn', [reason]];
      break;
    case 'backoff':
      value = next && behind < 0 ? ['Retry ', { at: next, form: 'in' }] : 'Retrying';
      [tone, note] = ['warn', [reason, ran]];
      break;
    case 'off':
      [value, tone, note] = ['Off', '', [reason]];
      break;
    default:
      phase = !next ? 'soon' : behind < 0 ? 'ahead' : behind < GRACE ? 'due' : 'overdue';
      value = { soon: 'Starting soon', ahead: ['Next ', { at: next, form: 'in' }], due: 'Due now', overdue: 'Overdue' }[phase];
      if (phase === 'overdue') [tone, note] = ['warn', [keep('Due ', { at: next, form: 'ago' }), often, ran]];
  }
  // A source of a task that failed lately, while the task runs on.
  const failing = itemsOf(task.sources).filter((source) => source.state === 'backoff').length;
  if (failing && task.state !== 'backoff') note.push(keep(`${failing} of ${itemsOf(task.sources).filter((source) => source.state !== 'off').length} retrying`));
  const times = [next && task.state !== 'off' && `Next at ${clockTime(next)}`, last && `last at ${clockTime(last)}`].filter(Boolean).join(', ');
  return {
    key: entry.key, name: entry.label ?? task.label, value, tone, phase, live: task.state === 'running',
    note: joined(note), title: [entry.what, times].filter(Boolean).join('. '),
  };
}
/** Parts of a note, a middle dot between each. */
const joined = (parts) => parts.filter(filled).flatMap((part, i) => (i ? [' · ', part] : [part])).flat();
/** What the last pass of a worker ran into, after what its row says. */
function trouble(row, ...problems) {
  if (!row || !problems.some(Boolean)) return;
  row.note = joined([[row.note].flat(), ...problems]);
  if (row.tone === 'ok') row.tone = 'warn';
}

function workRows(status) {
  const inventory = status.inventory ?? {};
  const known = new Set(WORK.flatMap(({ task, unit }) => [task && `task:${task}`, unit && `unit:${unit}`]));
  const entries = [...WORK,
    ...itemsOf(pulled.schedule?.tasks).filter((task) => !known.has(`task:${task.id}`) && !ELSEWHERE.has(task.id)).map((task) => ({ key: task.id, task: task.id })),
    ...Object.keys(inventory).filter((name) => !known.has(`unit:${name}`)).sort().map((name) => ({ key: name, unit: name, label: sentence(name) }))];
  const rows = [];
  for (const entry of entries) {
    const unit = entry.unit ? inventory[entry.unit] : null;
    const task = entry.task ? scheduleTask(entry.task) : null;
    const counted = unit && unit.state !== 'not_applicable';
    if (task && !(counted && ['stalled', 'unavailable'].includes(unit.state))) rows.push(taskRow(entry, task, unit));
    else if (counted) rows.push(unitRow(entry, unit));
  }
  const unreadable = Number(status.series_unreadable) || 0;
  trouble(rows.find((r) => r.key === 'series'), status.last_series_error, unreadable ? `${plural(unreadable, 'series')} could not be read.` : null);
  trouble(rows.find((r) => r.key === 'library'), status.last_upgrade_error);
  // What is off goes last: it waits for nothing.
  rows.sort((a, b) => (a.tone === '' && a.value === 'Off') - (b.tone === '' && b.value === 'Off'));
  // Startup checks the stored data before the work starts.
  const startup = status.startup ?? {};
  if (startup.state === 'validating') {
    rows.unshift({ key: 'startup', name: 'Startup', value: `Checking stored data · step ${count(Number(startup.stages_done) + 1)} of ${count(startup.stages)}`, tone: 'warn',
      title: 'Mynou checks what it stored before it starts working on it.' });
  }
  return rows;
}

function paintWork() {
  const el = $('#health-work');
  const status = data.get('status')?.data;
  // The schedule is read with the rest: its rows wait for it, once.
  if (!status?.inventory || (!pulled.schedule && !errors.schedule)) { loading(el, 8); return; }
  paintRows(el, workRows(status));
}

// ----------------------------------------------------- the nav's dot --
/** What fails now, from the pushed topics alone: a dot beside Status in the
    navigation says so on every page. */
function failures() {
  const status = data.get('status')?.data;
  if (!status?.inventory) return 0;
  const rows = [...systemRows(status), ...serviceRows(status), ...workRows(status), ...(data.get('indexers') ? sourceRows() : [])];
  return rows.filter((r) => r.tone === 'bad').length;
}

let marking = false;
function markNav() {
  if (marking) return;
  marking = true;
  requestAnimationFrame(() => {
    marking = false;
    const n = failures();
    const words = n ? `, ${plural(n, 'problem')}` : '';
    for (const dot of document.querySelectorAll('.nav-alert')) {
      dot.hidden = !n;
      dot.title = words.slice(2);
      if (dot.textContent !== words) dot.replaceChildren(h('span', { class: 'visually-hidden' }, words));
    }
  });
}

// ------------------------------------------------------------ the view --
views.status = {
  init() {
    $('#status-tabs').addEventListener('click', (event) => {
      const button = event.target.closest('button[data-tab]');
      if (button && button.getAttribute('aria-pressed') !== 'true') location.hash = button.dataset.tab === 'logs' ? '#status/logs' : '#status';
    });
    $('#view-status a[href="/api/report"]').addEventListener('click', () => toast('Preparing the report. Your browser downloads it in a moment.'));
    link.addEventListener('topic', ({ detail }) => { if (['status', 'indexers', 'feeds', 'irc', 'requesters', 'stats'].includes(detail.topic)) markNav(); });
    logs.init();
  },
  render() {
    const tab = tabOf(currentParam());
    for (const button of $('#status-tabs').children) {
      const pressed = String(button.dataset.tab === tab);
      if (button.getAttribute('aria-pressed') !== pressed) button.setAttribute('aria-pressed', pressed);
    }
    $('#status-health').hidden = tab !== 'health';
    $('#status-logs').hidden = tab !== 'logs';
    if (tab === 'logs') { stopTicking(); logs.render(); } else renderHealth();
  },
  leave() {
    clearTimeout(reading.timer);
    reading.timer = 0;
    stopTicking();
    logs.leave();
  },
  page() {
    return tabOf(currentParam()) === 'logs' ? $('#status-logs') : $('#status-health');
  },
};
