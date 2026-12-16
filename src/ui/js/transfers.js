import { formatBytes, mediaLabel } from './format.js';
import { $, h, icon, reconcile } from './dom.js';
import { act, openDetail, toast } from './components.js';
import { link } from './link.js';
import { data, views, itemsOf, currentView, currentParam, setCurrentView } from './store.js';
import { replaceAddress } from './router.js';
import { setupPane, showInPane, hidePane, paneId, shortDuration } from './pane.js';

// Transfers: every native torrent in one table, as a desktop torrent client
// shows them. The `transfer-rows` topic sends every row once, then only what
// changed; the page sorts, filters and searches here, and draws only the rows
// on screen, so thousands of transfers scroll smoothly.

/** The base64 of a file, without its data URL prefix. */
const base64Of = (file) => new Promise((resolve, reject) => {
  const reader = new FileReader();
  reader.addEventListener('load', () => resolve(String(reader.result).split(',', 2)[1] ?? ''));
  reader.addEventListener('error', () => reject(new Error('The file could not be read')));
  reader.readAsDataURL(file);
});

/** What became of an added torrent, in a sentence. */
function outcome(result) {
  if (result.matched === 'season') {
    const pack = result.pack ?? {};
    const first = itemsOf(pack.jobs)[0]?.request;
    return `Season pack for ${first?.title ?? 'a followed series'}: ${pack.submitted ?? 0} episode${pack.submitted === 1 ? '' : 's'} on their way`;
  }
  if (result.matched) return `Downloading for ${mediaLabel(result.job?.request)}`;
  return `${result.note ?? 'No match in your library'}: downloading it as a plain transfer`;
}

function openAddTorrent() {
  const source = h('input', { name: 'source', type: 'text', placeholder: 'magnet:?xt=… or a link to a .torrent file', spellcheck: 'false', autocomplete: 'off' });
  const file = h('input', { name: 'torrent', type: 'file', accept: '.torrent,application/x-bittorrent' });
  const submit = h('button', { type: 'submit', class: 'primary' }, icon('down'), 'Add');
  const form = h('form', { class: 'sheet' },
    h('p', { class: 'muted' }, 'Mynou matches the release name with your library: a film, an episode or a season of a followed series takes it as its release. Anything else downloads as a plain transfer.'),
    h('label', { class: 'field' }, 'Magnet link or torrent URL', source),
    h('label', { class: 'field' }, 'Or a .torrent file', file),
    h('div', { class: 'actions' }, submit));
  // One source at a time: choosing one clears the other.
  source.addEventListener('input', () => { if (source.value) file.value = ''; });
  file.addEventListener('change', () => { if (file.files.length) source.value = ''; });
  form.addEventListener('submit', (event) => {
    event.preventDefault();
    act(submit, async () => {
      const chosen = file.files[0];
      if (!chosen && !source.value.trim()) throw new Error('Paste a magnet link or choose a .torrent file');
      // A .torrent can outgrow a WebSocket frame: it goes over plain HTTP.
      const result = chosen
        ? await link.http('POST', '/api/torrents', { torrent: await base64Of(chosen) })
        : await link.call('POST', '/api/torrents', { source: source.value.trim() });
      $('#detail').close();
      toast(outcome(result), result.matched ? 'ok' : 'warn');
    });
  });
  openDetail('Add a torrent', form);
  source.focus();
}

/** The choice to delete the files too, and what stays even then. */
const filesChoice = (box) => [
  h('label', { class: 'field check' }, box, 'Also delete the downloaded files'),
  h('p', { class: 'hint' }, 'Files another transfer also uses stay until the last of them is removed. Files of a torrent added to a folder stay too if they are not checked yet or failed the check.'),
];

/** Confirms a removal; the downloaded files go too only when asked. */
export function openRemove(transfer, title, removed) {
  const files = h('input', { type: 'checkbox' });
  const remove = h('button', { type: 'submit', class: 'destructive' }, icon('trash'), 'Remove');
  const form = h('form', { class: 'sheet' },
    h('p', { class: 'muted' }, 'The transfer stops and leaves the list. A film or an episode still waiting on it is cancelled; what is already in your library stays.'),
    filesChoice(files),
    h('div', { class: 'actions' },
      h('button', { type: 'button', class: 'secondary', onclick: () => $('#detail').close() }, 'Keep it'), remove));
  form.addEventListener('submit', (event) => {
    event.preventDefault();
    act(remove, async () => {
      await link.call('POST', `/api/transfers/${encodeURIComponent(transfer.id)}/remove`, { delete_files: files.checked });
      $('#detail').close();
      removed?.();
    }, files.checked ? 'Removed; its files go too, unless another transfer uses them' : 'Removed; the files stay in the download folder');
  });
  openDetail(`Remove ${title}?`, form);
}

// ------------------------------------------------------------- words --
const STATUS = {
  downloading: ['Downloading', 'accent'], ready: ['Seeding', 'ok'], selected_ready: ['Seeding selected files', 'ok'],
  queued_seed: ['Waiting to seed', 'muted'], seed_limited: ['Seeding goal reached', 'muted'], paused: ['Paused', 'muted'],
  verifying: ['Checking', 'warn'], failed: ['Error', 'bad'], queued: ['Queued', 'muted'],
};
const TRACKER = {
  working: ['Working', 'ok'], warning: ['Warning', 'warn'], error: ['Error', 'bad'], announcing: ['Announcing', 'accent'],
  waiting: ['Not contacted yet', 'muted'], idle: ['Idle', 'muted'], none: ['No tracker', 'muted'],
};
const STATES = [
  ['all', 'All statuses'], ['downloading', 'Downloading'], ['seeding', 'Seeding'], ['paused', 'Paused'], ['checking', 'Checking'],
  ['queued', 'Queued'], ['errored', 'Errored'], ['finished', 'Finished'], ['seed_only', 'Seed only'], ['cross_seeded', 'Cross-seeded'],
];
const CATEGORIES = [['', 'All categories'], ['movie', 'Films'], ['series', 'Series'], ['other', 'Other']];
const CATEGORY = { movie: 'Film', series: 'Series' };
const STATE_RANK = ['downloading', 'checking', 'queued', 'seeding', 'paused', 'finished', 'errored'];
/** The tracker filter of the transfers whose data is on that tracker and no other. */
const ONLY = '!only:';
const VPN_STATES = {
  protected: 'Protected', connecting: 'Connecting', reconnecting: 'Reconnecting', disabled: 'Off',
  blocked: 'Blocked', error: 'Error', external: 'Not managed here',
};
const VERBS = { pause: 'Paused', resume: 'Resumed', recheck: 'Checking again', remove: 'Removed' };
const plural = (n, word) => `${n.toLocaleString()} ${word}${n === 1 ? '' : 's'}`;
const shortDate = (() => {
  const format = new Intl.DateTimeFormat(undefined, { dateStyle: 'short', timeStyle: 'short' });
  return (seconds) => (Number(seconds) ? format.format(Number(seconds) * 1000) : '');
})();
const speed = (bps) => (Number(bps) ? `${formatBytes(bps)}/s` : '');
const nameOf = (row) => row.name || row.title || `Transfer ${row.id.slice(0, 8)}`;
const count = (here, swarm) => (swarm === null || swarm === undefined ? String(here) : `${here} (${swarm})`);
/** A status in words and its tone, with what explains it. A tracker that
 *  answers with an error makes it an error, as the service counts it. */
function statusOf(row) {
  if (row.tracker_status === 'error') return ['Error', 'bad', row.tracker_message || 'The tracker answers with an error'];
  const [text, tone] = STATUS[row.status] ?? [row.status, 'muted'];
  return [text, tone, row.message];
}

// ----------------------------------------------------------- columns --
// Each column: its width in pixels, how it sorts (a number or a text, null
// last), whether it sorts largest first, and what its cell says.
const COLUMNS = [
  { key: 'name', label: 'Name', width: 300, min: 140, value: (r) => nameOf(r).toLowerCase(), text: (r) => nameOf(r) },
  { key: 'size', label: 'Size', width: 84, num: true, desc: true, value: (r) => Number(r.size_bytes), text: (r) => formatBytes(r.size_bytes) },
  { key: 'progress', label: 'Progress', width: 120, desc: true, kind: 'progress', value: (r) => r.progress },
  { key: 'status', label: 'Status', width: 144, kind: 'status', value: (r) => STATE_RANK.indexOf(r.state) * 100 + Object.keys(STATUS).indexOf(r.status) },
  { key: 'down', label: 'Down', width: 88, num: true, desc: true, value: (r) => r.down_bps, text: (r) => speed(r.down_bps) },
  { key: 'up', label: 'Up', width: 88, num: true, desc: true, value: (r) => r.up_bps, text: (r) => speed(r.up_bps) },
  { key: 'eta', label: 'ETA', width: 84, num: true, value: (r) => r.eta_secs, text: (r) => (r.eta_secs ? shortDuration(r.eta_secs) : '') },
  { key: 'ratio', label: 'Ratio', width: 72, num: true, desc: true, value: (r) => r.ratio, text: (r) => (r.ratio === null ? '–' : Number(r.ratio).toFixed(2)) },
  { key: 'uploaded', label: 'Uploaded', width: 92, num: true, desc: true, value: (r) => Number(r.uploaded_bytes), text: (r) => formatBytes(r.uploaded_bytes) },
  { key: 'downloaded', label: 'Downloaded', width: 104, num: true, desc: true, value: (r) => Number(r.downloaded_bytes), text: (r) => formatBytes(r.downloaded_bytes) },
  { key: 'seeds', label: 'Seeds', width: 80, num: true, desc: true, value: (r) => r.seeds * 1e7 + Math.min(Number(r.swarm_seeds) || 0, 9999999), text: (r) => count(r.seeds, r.swarm_seeds) },
  { key: 'peers', label: 'Peers', width: 80, num: true, desc: true, value: (r) => r.peers * 1e7 + Math.min(Number(r.swarm_peers) || 0, 9999999), text: (r) => count(r.peers, r.swarm_peers) },
  { key: 'tracker_status', label: 'Tracker status', width: 124, kind: 'tracker', value: (r) => Object.keys(TRACKER).indexOf(r.tracker_status) },
  { key: 'tracker', label: 'Tracker', width: 140, value: (r) => r.tracker, text: (r) => r.tracker ?? '–' },
  { key: 'added', label: 'Added', width: 128, num: true, desc: true, value: (r) => r.added_at, text: (r) => shortDate(r.added_at) },
  { key: 'category', label: 'Category', width: 84, value: (r) => r.category, text: (r) => CATEGORY[r.category] ?? '–' },
  { key: 'folder', label: 'Save folder', width: 220, value: (r) => r.folder, text: (r) => r.folder },
];
const BY_KEY = new Map(COLUMNS.map((column) => [column.key, column]));
const DEFAULT_COLUMNS = ['name', 'size', 'progress', 'status', 'down', 'up', 'eta', 'ratio', 'seeds', 'peers', 'tracker_status', 'tracker', 'added'];
const SORTS = [['added', true, 'Newest first'], ['name', false, 'Name'], ['size', true, 'Largest first'], ['progress', false, 'Least done first'],
  ['down', true, 'Fastest download'], ['up', true, 'Fastest upload'], ['ratio', true, 'Highest ratio'], ['uploaded', true, 'Most uploaded'],
  ['status', false, 'Status'], ['tracker_status', false, 'Tracker status']];

// ------------------------------------------------------------- state --
const SAVED = 'mynou.transfers';
const prefs = {
  columns: DEFAULT_COLUMNS, widths: {}, sort: 'added', desc: true,
  state: 'all', category: '', tracker: '', pane: false, paneHeight: 0,
};
try { Object.assign(prefs, JSON.parse(localStorage.getItem(SAVED) ?? '{}')); } catch { /* storage unavailable: the defaults */ }
prefs.columns = ['name', ...prefs.columns.filter((key) => key !== 'name' && BY_KEY.has(key))];
if (!BY_KEY.has(prefs.sort)) prefs.sort = 'added';
function save() {
  try { localStorage.setItem(SAVED, JSON.stringify(prefs)); } catch { /* the choice lasts for this page */ }
}

const rows = new Map();           // id -> row, as the service sent it
const state = {
  totals: null, error: '', loaded: false, version: 0, watching: false,
  query: '', list: [], listed: '', param: undefined, reveal: '', queued: false,
  groups: new Map(), grouped: -1,
};
const sel = { ids: new Set(), anchor: '', active: '' };
const metrics = { row: 34, head: 34 };
const OVERSCAN = 8;
/** A phone shows cards, and the details over the whole screen. */
const phone = () => matchMedia('(max-width: 40rem)').matches;

const shown = () => prefs.columns.map((key) => BY_KEY.get(key));

// ------------------------------------------------------------ filter --
/** Whether a row is in a status group, or one of the two filters over them. */
function inState(row, key) {
  if (key === 'seed_only') return row.seed_only;
  if (key === 'cross_seeded') return row.shared_count > 0;
  return row.state === key;
}

function keeps(row, query) {
  if (prefs.state !== 'all' && !inState(row, prefs.state)) return false;
  if (prefs.category && (row.category ?? 'other') !== prefs.category) return false;
  if (prefs.tracker === '!error' && row.tracker_status !== 'error') return false;
  if (prefs.tracker === '!warning' && row.tracker_status !== 'warning') return false;
  if (prefs.tracker === '!none' && row.tracker) return false;
  if (prefs.tracker && !prefs.tracker.startsWith('!') && row.tracker !== prefs.tracker) return false;
  if (prefs.tracker.startsWith(ONLY) && (row.tracker !== prefs.tracker.slice(ONLY.length) || !row.only_tracker)) return false;
  if (!query) return true;
  return row.id.startsWith(query) || [row.name, row.title, row.tracker].some((field) => field && field.toLowerCase().includes(query));
}

/** Orders by the chosen column, a missing value last either way, then by name. */
function sorter() {
  const column = BY_KEY.get(prefs.sort);
  const sign = prefs.desc ? -1 : 1;
  const name = BY_KEY.get('name').value;
  return (a, b) => {
    const x = column.value(a);
    const y = column.value(b);
    const missing = (x === null || x === undefined) - (y === null || y === undefined);
    if (missing) return missing;
    if (x !== null && x !== undefined && x !== y) return (x < y ? -1 : 1) * sign;
    const p = name(a);
    const q = name(b);
    return p < q ? -1 : p > q ? 1 : a.id < b.id ? -1 : 1;
  };
}

/** The rows the filter keeps, in order; read again only when something changed. */
function listed() {
  const key = JSON.stringify([state.version, prefs.state, prefs.category, prefs.tracker, prefs.sort, prefs.desc, state.query]);
  if (key !== state.listed) {
    state.listed = key;
    state.list = [...rows.values()].filter((row) => keeps(row, state.query)).sort(sorter());
    state.index = new Map(state.list.map((row, index) => [row.id, index]));
  }
  return state.list;
}

/** Selected transfers the filter shows, or the active one when none is. */
function targets() {
  listed();
  const ids = [...sel.ids].filter((id) => state.index.has(id));
  return ids.length ? ids : sel.active && state.index.has(sel.active) ? [sel.active] : [];
}

/** The rows of each group of transfers that seed the same data, by its key. */
function groups() {
  if (state.grouped !== state.version) {
    state.grouped = state.version;
    state.groups = new Map();
    for (const row of rows.values()) {
      if (!row.shared_group) continue;
      if (!state.groups.has(row.shared_group)) state.groups.set(row.shared_group, []);
      state.groups.get(row.shared_group).push(row);
    }
  }
  return state.groups;
}

/** Which trackers seed the same data as a row, and since when. */
function sharedTip(row) {
  const age = (member) => Number(member.added_at) || Infinity;
  const members = [...(groups().get(row.shared_group) ?? [])].sort((a, b) => age(a) - age(b) || (a.id < b.id ? -1 : 1));
  const lines = members.map((member) => [member.tracker ?? 'No tracker', member.added_at ? `since ${shortDate(member.added_at)}` : '',
    member.id === row.id ? '(this one)' : ''].filter(Boolean).join(' '));
  return `Seeded by ${row.shared_count + 1} transfers that share the same data:\n${lines.join('\n')}`;
}

// -------------------------------------------------------------- rail --
function counts() {
  const states = Object.fromEntries(STATES.map(([key]) => [key, 0]));
  const categories = { '': 0, movie: 0, series: 0, other: 0 };
  const trackers = new Map();   // host -> [its transfers, those only on it]
  let errors = 0;
  let warnings = 0;
  let none = 0;
  for (const row of rows.values()) {
    states.all++;
    states[row.state] = (states[row.state] ?? 0) + 1;
    if (row.seed_only) states.seed_only++;
    if (row.shared_count > 0) states.cross_seeded++;
    categories['']++;
    categories[row.category ?? 'other']++;
    if (row.tracker) {
      const counted = trackers.get(row.tracker) ?? [0, 0];
      counted[0]++;
      if (row.only_tracker) counted[1]++;
      trackers.set(row.tracker, counted);
    } else none++;
    if (row.tracker_status === 'error') errors++;
    if (row.tracker_status === 'warning') warnings++;
  }
  const hosts = [...trackers].sort((a, b) => b[1][0] - a[1][0] || (a[0] < b[0] ? -1 : 1));
  // Each host says how many of its transfers no other tracker has; once it
  // is chosen, an entry below it lists them: what would go if it closed.
  const only = (host, n) => [`${ONLY}${host}`, 'Only on this tracker', n, '', {
    sub: true, menu: `${host}, only here (${n.toLocaleString()})`, title: `Transfers whose data is on ${host} and on no other tracker`,
  }];
  const tracker = [['', 'All trackers', states.all], ['!error', 'Tracker errors', errors, 'bad'], ['!warning', 'Tracker warnings', warnings, 'warn'],
    ['!none', 'No tracker', none], ...hosts.flatMap(([host, [n, alone]]) => [
      [host, host, n, '', {
        count: `${n.toLocaleString()} · ${alone.toLocaleString()} only`, menu: `${host} (${n.toLocaleString()} · ${alone.toLocaleString()} only here)`,
        title: `${host}: ${plural(n, 'transfer')}, ${alone.toLocaleString()} on no other tracker`,
      }],
      ...(prefs.tracker === host || prefs.tracker === `${ONLY}${host}` ? [only(host, alone)] : []),
    ])];
  // A chosen tracker that left still shows, so the choice can be undone.
  if (prefs.tracker && !tracker.some(([key]) => key === prefs.tracker)) {
    tracker.push(prefs.tracker.startsWith(ONLY) ? only(prefs.tracker.slice(ONLY.length), 0) : [prefs.tracker, prefs.tracker.replace(/^!/, ''), 0]);
  }
  return {
    state: STATES.map(([key, text]) => [key, text, states[key] ?? 0, key === 'errored' && states.errored ? 'bad' : '']),
    category: CATEGORIES.map(([key, text]) => [key, text, categories[key]]),
    tracker: tracker.filter(([key, , n, , more]) => n || more?.sub || !key.startsWith('!') || key === prefs.tracker),
  };
}

function paintRail() {
  const groups = counts();
  const rail = $('#tx-rail');
  if (!rail.children.length) {
    rail.append(...[['state', 'Status'], ['category', 'Category'], ['tracker', 'Trackers']].map(([key, text]) =>
      h('section', { class: 'tx-group' }, h('h3', { id: `tx-rail-${key}` }, text),
        h('div', { class: 'tx-filters', role: 'group', 'aria-labelledby': `tx-rail-${key}`, dataset: { filter: key } }))));
  }
  for (const [key, items] of Object.entries(groups)) {
    reconcile($(`[data-filter="${key}"]`, rail), items, ([value]) => value || '*',
      () => h('button', { type: 'button', class: 'tx-filter' }, h('span'), h('small')),
      (el, [value, text, n, tone, more]) => {
        el.dataset.value = value;
        el.setAttribute('aria-pressed', String(prefs[key] === value));
        if (tone) el.dataset.tone = tone; else delete el.dataset.tone;
        el.classList.toggle('tx-sub', Boolean(more?.sub));
        setText(el.firstChild, text);
        const title = more?.title ?? text;
        if (el.title !== title) el.title = title;
        setText(el.lastChild, more?.count ?? n.toLocaleString());
      });
    // On a phone the same choices are menus.
    const menu = $(`#tx-${key}-menu`);
    const labels = items.map(([value, text, n, , more]) => [value, more?.menu ?? `${text} (${n.toLocaleString()})`]);
    const options = labels.map(([value, text]) => `${value}\u0000${text}`).join('\u0001');
    if (menu.dataset.options !== options) {
      menu.dataset.options = options;
      menu.replaceChildren(...labels.map(([value, text]) => h('option', { value }, text)));
    }
    menu.value = prefs[key];
  }
}

function choose(key, value) {
  if (prefs[key] === value) return;
  prefs[key] = value;
  save();
  afterFilter();
}

/** A filter or a search changed: the selection keeps only what still shows. */
function afterFilter() {
  listed();
  for (const id of sel.ids) if (!state.index.has(id)) sel.ids.delete(id);
  $('#tx-table').scrollTop = 0;
  schedule();
}

// ------------------------------------------------------------- table --
function template() {
  const widths = shown().map((column) => Math.max(column.min ?? 48, prefs.widths[column.key] ?? column.width));
  const table = $('#tx-table');
  table.style.setProperty('--tx-cols', `var(--tx-check) ${widths.map((w, i) => (i ? `${w}px` : `minmax(${w}px, 1fr)`)).join(' ')}`);
  table.style.setProperty('--tx-width', `calc(var(--tx-check) + ${widths.reduce((a, b) => a + b, 0)}px)`);
  table.setAttribute('aria-colcount', String(widths.length + 1));
}

function buildHeader() {
  const all = h('input', { type: 'checkbox', 'aria-label': 'Select every transfer shown', tabIndex: -1 });
  $('#tx-header').replaceChildren(h('div', { class: 'tx-cell tx-check', role: 'columnheader', 'aria-colindex': '1' }, all),
    ...shown().map((column, index) => h('div', { class: `tx-cell${column.num ? ' num' : ''}`, role: 'columnheader', 'aria-colindex': String(index + 2), dataset: { col: column.key } },
      h('button', { type: 'button', class: 'tx-sort', title: `Sort by ${column.label.toLowerCase()}` }, h('span', {}, column.label), icon('chevron', 'icon tx-arrow')),
      h('span', { class: 'tx-resize', dataset: { resize: column.key }, 'aria-hidden': 'true', title: 'Drag to resize; double-click for the usual width' }))));
  $('#tx-window').replaceChildren();
  template();
}

function paintHeader(list) {
  for (const el of $('#tx-header').children) {
    const key = el.dataset.col;
    if (!key) continue;
    const sorted = key === prefs.sort;
    el.setAttribute('aria-sort', sorted ? (prefs.desc ? 'descending' : 'ascending') : 'none');
    el.classList.toggle('sorted', sorted);
  }
  const all = $('#tx-header input');
  const chosen = list.length && list.filter((row) => sel.ids.has(row.id)).length;
  all.checked = Boolean(chosen) && chosen === list.length;
  all.indeterminate = Boolean(chosen) && chosen < list.length;
}

function createCell(column) {
  const cell = h('div', { class: `tx-cell${column.num ? ' num' : ''}`, role: 'gridcell', dataset: { col: column.key } });
  if (column.kind === 'progress') cell.append(h('span', { class: 'tx-bar' }, h('span')), h('span', { class: 'tx-pct' }));
  else if (column.kind) cell.append(h('span', { class: 'tx-dot' }), h('span', { class: 'tx-text' }));
  else cell.append(h('span', { class: 'tx-text' }));
  // The name tells when other transfers seed the same data: ×3 for three.
  if (column.key === 'name') cell.append(h('span', { class: 'badge tx-shared', dataset: { tone: 'accent' }, hidden: true }));
  return cell;
}

const setText = (el, text) => { if (el.textContent !== text) el.textContent = text; };

function paintCell(cell, column, row) {
  if (column.kind === 'progress') {
    const fraction = Math.min(1, Math.max(0, Number(row.progress) || 0));
    const value = String(Math.round(fraction * 1000) / 1000);
    if (cell.dataset.value !== value) { cell.dataset.value = value; cell.firstChild.style.setProperty('--p', value); }
    setText(cell.lastChild, `${Math.floor(fraction * 1000) / 10}%`);
    cell.dataset.tone = row.state === 'errored' ? 'bad' : fraction >= 1 ? 'ok' : row.paused ? 'muted' : 'accent';
    return;
  }
  if (column.kind) {
    const [text, tone, tip] = column.kind === 'status' ? statusOf(row) : [...(TRACKER[row.tracker_status] ?? [row.tracker_status, 'muted']), row.tracker_message];
    const label = column.kind === 'status' && row.seed_only && row.state === 'seeding' ? `${text} · seed only` : text;
    setText(cell.lastChild, label);
    if (cell.dataset.tone !== tone) cell.dataset.tone = tone;
    const title = tip ? `${label}: ${tip}` : label;
    if (cell.title !== title) cell.title = title;
    return;
  }
  const text = column.text(row);
  setText(cell.firstChild, text);
  const title = column.key === 'name' && row.title ? `${text}\n${row.title}` : column.key === 'name' || column.key === 'folder' || column.key === 'tracker' ? text : '';
  if (cell.title !== title) cell.title = title;
  if (column.key !== 'name') return;
  const badge = cell.lastChild;
  badge.hidden = !(row.shared_count > 0);
  if (badge.hidden) return;
  setText(badge, `×${row.shared_count + 1}`);
  const tip = sharedTip(row);
  if (badge.title !== tip) badge.title = tip;
}

function createRow() {
  const columns = shown();
  return h('div', { class: 'tx-row', role: 'row' },
    h('div', { class: 'tx-cell tx-check', role: 'gridcell', 'aria-colindex': '1' }, h('input', { type: 'checkbox', tabIndex: -1 })),
    columns.map(createCell),
    h('div', { class: 'tx-card', role: 'gridcell' }, h('span', { class: 'tx-dot' }), h('span', { class: 'tx-text' })));
}

function paintRow(el, { row, index }) {
  const columns = shown();
  if (el.id !== `tx-r-${row.id}`) el.id = `tx-r-${row.id}`;
  el.setAttribute('aria-rowindex', String(index + 2));
  const selected = sel.ids.has(row.id);
  el.setAttribute('aria-selected', String(selected));
  el.classList.toggle('active', row.id === sel.active);
  el.dataset.state = row.state;
  const check = el.firstChild.firstChild;
  check.checked = selected;
  const name = nameOf(row);
  if (check.getAttribute('aria-label') !== `Select ${name}`) check.setAttribute('aria-label', `Select ${name}`);
  for (const [at, column] of columns.entries()) paintCell(el.children[at + 1], column, row);
  // A phone shows a card: the name, then one line of what matters.
  const card = el.lastChild;
  const [status, tone] = statusOf(row);
  card.dataset.tone = tone;
  setText(card.lastChild, [status, `${Math.floor((Number(row.progress) || 0) * 100)}%`, formatBytes(row.size_bytes),
    row.down_bps && `↓ ${speed(row.down_bps)}`, row.up_bps && `↑ ${speed(row.up_bps)}`,
    row.tracker_status === 'error' && 'tracker error', row.shared_count > 0 && `cross-seeded ×${row.shared_count + 1}`].filter(Boolean).join(' · '));
}

function measure() {
  const table = $('#tx-table');
  metrics.row = $('.tx-probe', table).offsetHeight || 34;
  metrics.head = $('.tx-head', table).offsetHeight;
}

/** Draws the rows on screen, and a few around them. */
function paintWindow() {
  const list = listed();
  const table = $('#tx-table');
  const rowHeight = metrics.row;
  const top = table.scrollTop;
  const height = Math.max(0, table.clientHeight - metrics.head);
  const first = Math.max(0, Math.floor(top / rowHeight) - OVERSCAN);
  const last = Math.min(list.length, Math.ceil((top + height) / rowHeight) + OVERSCAN);
  $('#tx-rows').style.height = `${list.length * rowHeight}px`;
  $('#tx-window').style.transform = `translateY(${first * rowHeight}px)`;
  const slice = [];
  for (let index = first; index < last; index++) slice.push({ row: list[index], index });
  reconcile($('#tx-window'), slice, (item) => item.row.id, createRow, paintRow);
  const active = sel.active && document.getElementById(`tx-r-${sel.active}`);
  if (active) table.setAttribute('aria-activedescendant', active.id); else table.removeAttribute('aria-activedescendant');
  table.setAttribute('aria-rowcount', String(list.length + 1));
}

/** Scrolls so the row at `index` shows below the header. */
function reveal(index) {
  const table = $('#tx-table');
  const top = index * metrics.row;
  const height = table.clientHeight - metrics.head;
  if (top < table.scrollTop) table.scrollTop = top;
  else if (top + metrics.row > table.scrollTop + height) table.scrollTop = top + metrics.row - height;
}

function paintEmpty(list) {
  const empty = $('#tx-empty');
  const text = state.error ? state.error
    : !state.loaded ? 'Reading the transfers…'
    : !rows.size ? 'No transfer yet. Request a title, or add a torrent.'
    : !list.length ? 'No transfer matches this filter.' : '';
  setText(empty, text);
  empty.hidden = !text;
  empty.dataset.tone = state.error ? 'bad' : '';
}

function paintToolbar(list) {
  const chosen = targets();
  const selected = [...sel.ids].filter((id) => state.index.has(id)).length;
  setText($('#tx-selected'), selected ? `${plural(selected, 'transfer')} selected` : `${list.length.toLocaleString()} of ${plural(rows.size, 'transfer')}`);
  for (const button of document.querySelectorAll('[data-bulk]')) {
    if (button.getAttribute('aria-busy')) continue;
    button.disabled = !chosen.length;
  }
}

function paintStatus() {
  const bar = $('#tx-status');
  if (!bar.children.length) {
    bar.append(...['down', 'up', 'states', 'free', 'vpn'].map((key) => h('span', { class: 'tx-stat', dataset: { key } }, key === 'down' || key === 'up' ? icon(key) : null, h('span'))));
  }
  const totals = state.totals;
  const item = (key, text, tone) => {
    const el = $(`[data-key="${key}"]`, bar);
    el.hidden = !text;
    setText(el.lastChild, text ?? '');
    if (tone) el.dataset.tone = tone; else delete el.dataset.tone;
  };
  item('down', totals ? `${formatBytes(totals.down_bps)}/s` : '', '');
  item('up', totals ? `${formatBytes(totals.up_bps)}/s` : '', '');
  const states = totals?.counts ?? {};
  const parts = ['seeding', 'downloading', 'paused', 'checking', 'queued', 'errored', 'finished']
    .filter((key) => states[key]).map((key) => `${Number(states[key]).toLocaleString()} ${key}`);
  // The service lists 10,000 transfers at most, and says so.
  if (totals?.truncated) parts.push(`only the first ${rows.size.toLocaleString()} listed`);
  item('states', totals ? parts.join(' · ') || 'No transfer' : '');
  item('free', totals?.free_bytes ? `${formatBytes(totals.free_bytes)} free` : '');
  const status = data.get('status')?.data;
  const vpn = status?.vpn;
  const port = vpn?.forwarding === 'active' && vpn.forwarded_port ? vpn.forwarded_port : null;
  const vpnText = vpn?.state ? `VPN ${(VPN_STATES[vpn.state] ?? vpn.state).toLowerCase()}${port ? ` · port ${port} forwarded`
    : vpn.forwarding === 'acquiring' ? ' · asking for a port' : status?.peer_port ? ` · port ${status.peer_port}` : ''}` : '';
  item('vpn', vpnText, vpn?.state === 'protected' ? 'ok' : ['blocked', 'error'].includes(vpn?.state) ? 'bad' : vpn?.state && vpn.state !== 'disabled' ? 'warn' : '');
}

// -------------------------------------------------------------- pane --
function layoutPane() {
  const pane = $('#tx-pane');
  const split = $('#tx-split');
  pane.hidden = !prefs.pane;
  split.hidden = !prefs.pane;
  if (!prefs.pane) return;
  const main = $('#tx-main').clientHeight;
  const height = Math.round(Math.min(Math.max(prefs.paneHeight || main * 0.42, 140), Math.max(140, main - 120)));
  pane.style.setProperty('--tx-pane', `${height}px`);
  split.setAttribute('aria-valuenow', String(height));
  split.setAttribute('aria-valuemin', '140');
  split.setAttribute('aria-valuemax', String(Math.max(140, main - 120)));
}

function openDetails(id, scroll) {
  if (!id) return;
  prefs.pane = true;
  save();
  activate(id, { select: !sel.ids.has(id), scroll });
  layoutPane();
  showInPane(id, rows.get(id));
  replaceAddress(`#transfers/${encodeURIComponent(id)}`);
  schedule();
}

function closeDetails() {
  prefs.pane = false;
  save();
  hidePane();
  layoutPane();
  replaceAddress('#transfers');
  schedule();
  $('#tx-table').focus({ preventScroll: true });
}

function toggleDetails() {
  if (prefs.pane) closeDetails(); else if (sel.active) openDetails(sel.active); else { prefs.pane = true; save(); layoutPane(); showInPane('', null); schedule(); }
}

// --------------------------------------------------------- selection --
/** Makes a row the active one; `select` makes it the only selected row. */
function activate(id, { select = true, scroll = true } = {}) {
  sel.active = id;
  if (select) { sel.ids = new Set([id]); sel.anchor = id; }
  if (scroll) state.reveal = id;
  if (prefs.pane && paneId() !== id) { showInPane(id, rows.get(id)); replaceAddress(`#transfers/${encodeURIComponent(id)}`); }
  schedule();
}

function selectRange(from, to, add) {
  const list = listed();
  const a = state.index.get(from) ?? 0;
  const b = state.index.get(to) ?? 0;
  if (!add) sel.ids.clear();
  for (let index = Math.min(a, b); index <= Math.max(a, b); index++) sel.ids.add(list[index].id);
}

function toggle(id) {
  if (sel.ids.has(id)) sel.ids.delete(id); else sel.ids.add(id);
  sel.anchor = id;
}

function selectAll() {
  const list = listed();
  sel.ids = new Set(list.map((row) => row.id));
  schedule();
}

function clearSelection() {
  sel.ids.clear();
  schedule();
}

function move(delta, event) {
  const list = listed();
  if (!list.length) return;
  const at = state.index.get(sel.active);
  const index = Math.min(list.length - 1, Math.max(0, at === undefined ? 0 : at + delta));
  const id = list[index].id;
  if (event.shiftKey) {
    sel.anchor ||= sel.active || id;
    selectRange(sel.anchor, id, false);
    activate(id, { select: false });
  } else activate(id, { select: !(event.metaKey || event.ctrlKey) });
}

// ----------------------------------------------------------- actions --
async function control(action, ids, extra = {}) {
  let changed = 0;
  const failed = [];
  for (let at = 0; at < ids.length; at += 500) {
    const reply = await link.call('POST', '/api/transfers/control', { action, ids: ids.slice(at, at + 500), ...extra });
    changed += Number(reply?.changed) || 0;
    failed.push(...itemsOf(reply?.failed));
  }
  if (changed) toast(`${VERBS[action]}: ${plural(changed, 'transfer')}`);
  if (failed.length) toast(`${plural(failed.length, 'transfer')} could not change: ${failed[0].error}`, 'bad');
}

function confirmRemove(ids) {
  if (!ids.length) return;
  const one = ids.length === 1 ? rows.get(ids[0]) : null;
  const files = h('input', { type: 'checkbox' });
  const remove = h('button', { type: 'submit', class: 'destructive' }, icon('trash'), 'Remove');
  const form = h('form', { class: 'sheet' },
    h('p', { class: 'muted' }, `${one ? 'The transfer stops' : `${plural(ids.length, 'transfer')} stop`} and leave${one ? 's' : ''} the list. A film or an episode still waiting on ${one ? 'it' : 'one of them'} is cancelled; what is already in your library stays.`),
    filesChoice(files),
    h('div', { class: 'actions' },
      h('button', { type: 'button', class: 'secondary', onclick: () => $('#detail').close() }, 'Keep'), remove));
  form.addEventListener('submit', (event) => {
    event.preventDefault();
    act(remove, async () => {
      await control('remove', ids, { delete_files: files.checked });
      $('#detail').close();
      for (const id of ids) sel.ids.delete(id);
      schedule();
    });
  });
  openDetail(one ? `Remove ${nameOf(one)}?` : `Remove ${plural(ids.length, 'transfer')}?`, form);
}

function bulk(action, button) {
  const ids = targets();
  if (!ids.length) return;
  if (action === 'remove') { confirmRemove(ids); return; }
  if (button) act(button, () => control(action, ids));
  else control(action, ids).catch((error) => toast(error.message, 'bad'));
}

function openColumns() {
  const list = h('div', { class: 'tx-column-list' }, COLUMNS.map((column) => {
    const box = h('input', { type: 'checkbox', checked: prefs.columns.includes(column.key), disabled: column.key === 'name' });
    box.addEventListener('change', () => {
      prefs.columns = COLUMNS.map((c) => c.key).filter((key) => key === 'name' || (key === column.key ? box.checked : prefs.columns.includes(key)));
      save();
      buildHeader();
      schedule();
    });
    return h('label', { class: 'field check' }, box, column.label);
  }));
  const reset = h('button', { type: 'button', class: 'secondary', onclick: () => {
    prefs.columns = DEFAULT_COLUMNS;
    prefs.widths = {};
    save();
    buildHeader();
    schedule();
    $('#detail').close();
  } }, 'Restore the usual columns');
  openDetail('Columns', h('div', { class: 'sheet' }, h('p', { class: 'muted' }, 'Choose what the table shows. Drag the edge of a heading to resize its column.'), list, h('div', { class: 'actions' }, reset)));
}

// Each shortcut: its ways to type it, the keys of each apart, and what it does.
const SHORTCUTS = [
  [['/'], 'Find a transfer'], [['↑ ↓'], 'Move; with Shift, select along the way'], [['Home End'], 'First or last transfer'],
  [['Space'], 'Select or unselect'], [['Enter'], 'Show the details'], [['⌘ A', 'Ctrl A'], 'Select every transfer shown'],
  [['P'], 'Pause'], [['R'], 'Resume'], [['V'], 'Check the files again'], [['Delete'], 'Remove, after asking'],
  [['I'], 'Show or hide the details'], [['Esc'], 'Clear the selection, then close the details'], [['?'], 'This list'],
];
function openShortcuts() {
  const keys = (ways) => ways.flatMap((way, i) => [i ? ' or ' : '', ...way.split(' ').map((key) => h('kbd', {}, key))]);
  openDetail('Keyboard shortcuts', h('div', { class: 'sheet' }, h('dl', { class: 'tx-keys' },
    SHORTCUTS.map(([ways, text]) => h('div', {}, h('dt', {}, keys(ways)), h('dd', {}, text))))));
}

// ------------------------------------------------------------ paint --
function schedule() {
  if (state.queued) return;
  state.queued = true;
  requestAnimationFrame(() => { state.queued = false; paint(); });
}

function paint() {
  if (currentView() !== 'transfers') return;
  fit();
  const list = listed();
  if (state.rail !== state.version || state.railFilter !== `${prefs.state}|${prefs.category}|${prefs.tracker}`) {
    state.rail = state.version;
    state.railFilter = `${prefs.state}|${prefs.category}|${prefs.tracker}`;
    paintRail();
  }
  const menu = $('#tx-sort-menu');
  if (!menu.options.length) menu.append(...SORTS.map(([key, desc, text]) => h('option', { value: `${key}:${desc ? 'desc' : 'asc'}` }, text)));
  const sort = `${prefs.sort}:${prefs.desc ? 'desc' : 'asc'}`;
  if (![...menu.options].some((option) => option.value === sort)) menu.append(h('option', { value: sort }, `${BY_KEY.get(prefs.sort).label}${prefs.desc ? ', largest first' : ''}`));
  menu.value = sort;
  if (state.reveal && state.index.has(state.reveal)) { reveal(state.index.get(state.reveal)); state.reveal = ''; }
  paintWindow();
  paintHeader(list);
  paintEmpty(list);
  paintToolbar(list);
  paintStatus();
  if (prefs.pane && sel.active && paneId() === sel.active) showInPane(sel.active, rows.get(sel.active));
}

function receive({ detail }) {
  if (detail.topic !== 'transfer-rows') return;
  if (detail.status !== 200) {
    state.error = detail.data?.error ?? `The transfers could not be read (${detail.status})`;
    rows.clear();
    state.totals = null;
    state.loaded = true;
  } else {
    const update = detail.data ?? {};
    state.error = '';
    if (update.reset) rows.clear();
    for (const row of itemsOf(update.rows)) if (row?.id) rows.set(row.id, row);
    if (!update.done) return;
    for (const id of itemsOf(update.removed)) rows.delete(id);
    state.totals = update;
    state.loaded = true;
  }
  state.version++;
  for (const id of sel.ids) if (!rows.has(id)) sel.ids.delete(id);
  if (sel.active && !rows.has(sel.active) && state.loaded && !state.error && sel.active !== paneId()) sel.active = '';
  schedule();
}

/** The console fills the window below the heading; the table scrolls inside. */
function fit() {
  const box = $('#tx-console');
  if (!box.offsetParent) return;
  // A phone's navigation floats over the foot of the page: the console ends above it.
  const nav = $('#mobile-nav');
  const below = nav && getComputedStyle(nav).display !== 'none' ? Math.max(0, innerHeight - nav.getBoundingClientRect().top) : 0;
  // Offsets, not the box on screen: a view that rises in is moved while it does.
  let top = 0;
  for (let el = box; el; el = el.offsetParent) top += el.offsetTop;
  const height = `${Math.max(380, Math.round(innerHeight - top - below - 16))}px`;
  if (box.style.getPropertyValue('--tx-height') === height) return;
  box.style.setProperty('--tx-height', height);
  measure();
  layoutPane();
}

function typing(target) {
  return Boolean(target.closest?.('input:not([type="checkbox"]), textarea, select, [contenteditable]'));
}

function keyboard(event) {
  if (currentView() !== 'transfers' || document.querySelector('dialog[open]') || event.altKey) return;
  const key = event.key;
  const command = event.metaKey || event.ctrlKey;
  if (typing(event.target)) return;
  const onButton = Boolean(event.target.closest?.('button, a, [role="separator"]'));
  if (key === '/' && !command) { event.preventDefault(); $('#tx-search').focus(); $('#tx-search').select(); return; }
  if (key === '?') { event.preventDefault(); openShortcuts(); return; }
  if (command && (key === 'a' || key === 'A')) { event.preventDefault(); selectAll(); return; }
  if (command) return;
  if (key === 'Escape') {
    if (sel.ids.size) clearSelection(); else if (prefs.pane) closeDetails();
    return;
  }
  const lower = key.length === 1 ? key.toLowerCase() : key;
  if (lower === 'p') { event.preventDefault(); bulk('pause'); return; }
  if (lower === 'r') { event.preventDefault(); bulk('resume'); return; }
  if (lower === 'v') { event.preventDefault(); bulk('recheck'); return; }
  if (lower === 'i') { event.preventDefault(); toggleDetails(); return; }
  if (key === 'Delete' || key === 'Backspace') { event.preventDefault(); bulk('remove'); return; }
  // Moving and choosing belong to the table, not to a focused button.
  if (onButton || (event.target !== document.body && !event.target.closest?.('#tx-table'))) return;
  const page = Math.max(1, Math.floor(($('#tx-table').clientHeight - metrics.head) / metrics.row) - 1);
  const moves = { ArrowDown: 1, ArrowUp: -1, PageDown: page, PageUp: -page, Home: -Infinity, End: Infinity };
  if (key in moves) {
    event.preventDefault();
    const list = listed();
    const at = state.index.get(sel.active);
    const delta = moves[key] === Infinity ? list.length : moves[key] === -Infinity ? -list.length : at === undefined ? 0 : moves[key];
    move(delta, event);
    return;
  }
  if (key === ' ' && sel.active) { event.preventDefault(); toggle(sel.active); schedule(); return; }
  if (key === 'Enter' && sel.active) { event.preventDefault(); openDetails(sel.active); }
}

function resizeColumn(event) {
  const handle = event.target.closest('[data-resize]');
  if (!handle || event.button !== 0) return;
  event.preventDefault();
  event.stopPropagation();
  const column = BY_KEY.get(handle.dataset.resize);
  const start = event.clientX;
  const width = handle.parentElement.getBoundingClientRect().width;
  handle.setPointerCapture(event.pointerId);
  handle.classList.add('dragging');
  const moved = (e) => { prefs.widths[column.key] = Math.round(Math.max(column.min ?? 48, width + e.clientX - start)); template(); };
  const done = () => {
    handle.classList.remove('dragging');
    handle.removeEventListener('pointermove', moved);
    handle.removeEventListener('pointerup', done);
    handle.removeEventListener('pointercancel', done);
    save();
  };
  handle.addEventListener('pointermove', moved);
  handle.addEventListener('pointerup', done);
  handle.addEventListener('pointercancel', done);
}

function resizePane(event) {
  if (event.button !== 0) return;
  event.preventDefault();
  const split = event.currentTarget;
  const bottom = $('#tx-main').getBoundingClientRect().bottom;
  split.setPointerCapture(event.pointerId);
  split.classList.add('dragging');
  const moved = (e) => { prefs.paneHeight = Math.round(bottom - e.clientY); layoutPane(); };
  const done = () => {
    split.classList.remove('dragging');
    split.removeEventListener('pointermove', moved);
    split.removeEventListener('pointerup', done);
    split.removeEventListener('pointercancel', done);
    save();
    schedule();
  };
  split.addEventListener('pointermove', moved);
  split.addEventListener('pointerup', done);
  split.addEventListener('pointercancel', done);
}

views.transfers = {
  init() {
    $('#torrent-add').addEventListener('click', openAddTorrent);
    setupPane({ close: closeDetails, remove: confirmRemove });
    buildHeader();
    const table = $('#tx-table');
    // Scrolling only draws the rows that come into view.
    let scrolling = false;
    table.addEventListener('scroll', () => {
      if (scrolling) return;
      scrolling = true;
      requestAnimationFrame(() => { scrolling = false; paintWindow(); });
    }, { passive: true });
    new ResizeObserver(() => { measure(); schedule(); }).observe(table);
    addEventListener('resize', () => { if (currentView() === 'transfers') fit(); });
    $('#tx-header').addEventListener('pointerdown', resizeColumn);
    $('#tx-header').addEventListener('dblclick', (event) => {
      const handle = event.target.closest('[data-resize]');
      if (!handle) return;
      delete prefs.widths[handle.dataset.resize];
      save();
      template();
    });
    $('#tx-header').addEventListener('click', (event) => {
      if (event.target.closest('input')) {
        const list = listed();
        if (list.length && list.every((row) => sel.ids.has(row.id))) clearSelection(); else selectAll();
        return;
      }
      const head = event.target.closest('.tx-sort')?.parentElement;
      if (!head) return;
      const column = BY_KEY.get(head.dataset.col);
      if (prefs.sort === column.key) prefs.desc = !prefs.desc; else { prefs.sort = column.key; prefs.desc = Boolean(column.desc); }
      save();
      if (sel.active) state.reveal = sel.active;
      schedule();
    });
    const list = $('#tx-window');
    list.addEventListener('click', (event) => {
      const el = event.target.closest('.tx-row');
      if (!el) return;
      const id = el.dataset.key;
      if (event.target.closest('.tx-check')) { toggle(id); sel.active = id; }
      else if (event.shiftKey && sel.anchor) { selectRange(sel.anchor, id, event.metaKey || event.ctrlKey); sel.active = id; }
      else if (event.metaKey || event.ctrlKey) { toggle(id); sel.active = id; }
      else {
        // A click shows the transfer's details, as the only one selected.
        activate(id, { scroll: false });
        openDetails(id, false);
        if (phone()) return;
      }
      if (prefs.pane && paneId() !== sel.active) { showInPane(sel.active, rows.get(sel.active)); replaceAddress(`#transfers/${encodeURIComponent(sel.active)}`); }
      table.focus({ preventScroll: true });
      schedule();
    });
    // Shift-click selects a range, not the text under the pointer.
    list.addEventListener('mousedown', (event) => { if (event.shiftKey) event.preventDefault(); });
    const search = $('#tx-search');
    search.addEventListener('input', () => { state.query = search.value.trim().toLowerCase(); afterFilter(); });
    search.addEventListener('keydown', (event) => {
      if (event.key === 'Escape') { event.preventDefault(); if (search.value) { search.value = ''; state.query = ''; afterFilter(); } else table.focus(); }
      if (event.key === 'ArrowDown' || event.key === 'Enter') { event.preventDefault(); if (!sel.active) move(0, event); table.focus(); }
    });
    $('#tx-rail').addEventListener('click', (event) => {
      const button = event.target.closest('button[data-value]');
      if (button) choose(button.closest('[data-filter]').dataset.filter, button.dataset.value);
    });
    for (const key of ['state', 'category', 'tracker']) $(`#tx-${key}-menu`).addEventListener('change', (event) => choose(key, event.target.value));
    $('#tx-sort-menu').addEventListener('change', (event) => {
      const [key, order] = event.target.value.split(':');
      prefs.sort = key;
      prefs.desc = order === 'desc';
      save();
      schedule();
    });
    for (const button of document.querySelectorAll('[data-bulk]')) button.addEventListener('click', () => bulk(button.dataset.bulk, button));
    $('#tx-columns').addEventListener('click', openColumns);
    $('#tx-keys').addEventListener('click', openShortcuts);
    const split = $('#tx-split');
    split.addEventListener('pointerdown', resizePane);
    split.addEventListener('keydown', (event) => {
      const step = { ArrowUp: 24, ArrowDown: -24 }[event.key];
      if (!step) return;
      event.preventDefault();
      prefs.paneHeight = ($('#tx-pane').offsetHeight || 200) + step;
      layoutPane();
      save();
    });
    document.addEventListener('keydown', keyboard);
    link.addEventListener('topic', receive);
  },
  leave() {
    // Another page of this view keeps its rows; another view lets them go.
    setTimeout(() => {
      if (currentView() === 'transfers' || !state.watching) return;
      link.unwatch('transfer-rows');
      hidePane();
      state.watching = false;
      state.loaded = false;
      state.param = undefined;
      rows.clear();
      state.version++;
    });
  },
  render() {
    if (!state.watching) {
      state.watching = true;
      link.watch('transfer-rows');
      fit();
      requestAnimationFrame(fit);
    }
    let param = currentParam();
    // An address such as #transfers/tracker=!error, from the status page, shows
    // what that one filter keeps; the address then names the page alone.
    const filter = /^(state|category|tracker)=(.{0,255})$/.exec(param);
    if (filter) {
      const [, key, value] = filter;
      const known = { state: STATES.map(([id]) => id), category: CATEGORIES.map(([id]) => id) }[key];
      if (!known || known.includes(value)) {
        Object.assign(prefs, { state: 'all', category: '', tracker: '' }, { [key]: value });
        save();
        state.query = '';
        $('#tx-search').value = '';
        afterFilter();
      }
      param = '';
      setCurrentView('transfers', param);
      replaceAddress('#transfers');
    }
    if (param !== state.param) {
      state.param = param;
      if (param) openDetails(param, true);
      else if (prefs.pane && phone()) { prefs.pane = false; layoutPane(); }
      else if (prefs.pane) { layoutPane(); showInPane(sel.active, rows.get(sel.active)); }
    }
    schedule();
  },
};
