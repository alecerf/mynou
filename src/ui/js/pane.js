import { formatBytes, relativeTime, dateTime, label, fractionOf } from './format.js';
import { $, h, icon } from './dom.js';
import { act, copyText, toast } from './components.js';
import { link } from './link.js';
import { itemsOf } from './store.js';

// The details pane under the transfer table: one transfer at a time, read
// from its own topic every second while it is open, in four tabs.

const TABS = [['general', 'General'], ['trackers', 'Trackers'], ['peers', 'Peers'], ['files', 'Files']];
const TRACKER_STATES = {
  working: ['Working', 'ok'], error: ['Error', 'bad'], announcing: ['Announcing', 'accent'], waiting: ['Not contacted yet', 'warn'],
};
/** What a transfer is among those that seed the same data, when Mynou knows. */
const ROLES = { original: 'Original download', cross_seed: 'Cross-seed' };

const pane = { id: '', topic: '', tab: 'general', transfer: null, row: null, error: '', last: '', el: null, body: null, hooks: {} };

/** Seconds as "3 h 20 min", "2 d 4 h": short enough for a table cell. */
export function shortDuration(seconds) {
  const s = Math.max(0, Math.round(Number(seconds) || 0));
  if (s < 60) return `${s} s`;
  const m = Math.round(s / 60);
  if (m < 60) return `${m} min`;
  const hours = Math.floor(m / 60);
  if (hours < 48) return `${hours} h${m % 60 ? ` ${m % 60} min` : ''}`;
  const days = Math.floor(hours / 24);
  return days < 365 ? `${days} d${hours % 24 ? ` ${hours % 24} h` : ''}` : '∞';
}

const count = (value) => (value === null || value === undefined || value === '' ? '–' : String(value));
const share = (progress) => (progress === null || progress === undefined ? '–' : `${Math.round(fractionOf(progress) * 100)}%`);
const cell = (text, className) => h('td', className ? { class: className } : {}, text);
function table(caption, headings, rows, empty) {
  if (!rows.length) return h('p', { class: 'tx-pane-empty' }, empty);
  return h('div', { class: 'tx-pane-scroll' }, h('table', { class: 'detail-table' },
    h('caption', { class: 'visually-hidden' }, caption),
    h('thead', {}, h('tr', {}, headings.map(([text, className]) => h('th', { scope: 'col', class: className }, text)))),
    h('tbody', {}, rows)));
}
/** Which identity a transfer shows its trackers and peers: never what it sends. */
const identityOf = (identity) => (identity === undefined ? null : identity
  ? `Entry ${Number(identity.index) + 1} of Settings, Downloads: ${itemsOf(identity.trackers).join(', ')}` : 'Mynou’s own');
/** Facts as a grid, each label above its value; empty values are left out. */
const facts = (pairs) => h('dl', { class: 'fact-grid tx-facts' },
  pairs.filter(([, value]) => value !== null && value !== undefined && value !== '')
    .map(([term, value]) => h('div', {}, h('dt', {}, term), h('dd', {}, value instanceof Node ? value : String(value)))));

/** The other transfers that seed the same data: on which tracker, under
 *  which name when it differs, since when, and which one is the original. */
function sharedWith(t, row) {
  const others = Array.isArray(t.shared_with) ? t.shared_with : [];
  if (!others.length) return null;
  const name = row?.name || t.name;
  const own = ROLES[t.shared_role];
  return h('section', { class: 'tx-shared-with' },
    h('h3', {}, 'Shared with', h('small', {}, [`${others.length} other transfer${others.length === 1 ? '' : 's'} seed the same data`,
      own && `this one: ${own.toLowerCase()}`].filter(Boolean).join(' · '))),
    table('Transfers that seed the same data', [['Tracker'], ['Name'], ['Added'], ['Role']], others.map((other) => {
      const renamed = other.name && other.name !== name;
      return h('tr', {},
        h('td', { class: 'mono' }, h('a', { href: `#transfers/${encodeURIComponent(other.id)}`, title: 'Show this transfer' }, other.tracker_host ?? 'No tracker')),
        cell(renamed ? other.name : 'Same name', renamed ? 'path' : 'quiet'),
        cell(other.added_at ? dateTime(other.added_at) : '–'),
        cell(ROLES[other.role] ?? '–', other.role ? '' : 'quiet'));
    }), ''));
}

function general(t, row) {
  const total = Number(t.total_bytes) || Number(row?.size_bytes) || 0;
  const received = Number(t.downloaded_bytes) || 0;
  const sent = Number(t.uploaded_bytes) || 0;
  const limits = [Number(t.effective_policy?.download_limit_bps) && `↓ ${formatBytes(t.effective_policy.download_limit_bps)}/s`,
    Number(t.effective_policy?.upload_limit_bps) && `↑ ${formatBytes(t.effective_policy.upload_limit_bps)}/s`].filter(Boolean).join(' · ');
  const folder = row?.folder || '';
  const copy = folder ? h('button', { type: 'button', class: 'text-link tx-copy', onclick: async () => {
    try { await copyText(folder); toast('Folder copied'); } catch { toast('This browser does not allow copying here', 'bad'); }
  } }, folder) : null;
  return h('div', { class: 'tx-general' }, facts([
    ['Downloaded for', row?.title],
    ['Status', [label('transfer', t.status ?? row?.status ?? 'queued'), t.message].filter(Boolean).join(': ')],
    ['Progress', `${share(t.progress)}${total ? ` of ${formatBytes(total)}` : ''}`],
    ['Download speed', row && row.down_bps ? `${formatBytes(row.down_bps)}/s` : '–'],
    ['Upload speed', row && row.up_bps ? `${formatBytes(row.up_bps)}/s` : '–'],
    ['Time left', row?.eta_secs ? shortDuration(row.eta_secs) : null],
    ['Received', formatBytes(received)],
    ['Sent', formatBytes(sent)],
    ['Ratio', row?.ratio === null || row?.ratio === undefined ? '–' : Number(row.ratio).toFixed(2)],
    ['Seeds', row ? `${row.seeds} connected${row.swarm_seeds !== null ? `, ${row.swarm_seeds} in the swarm` : ''}` : null],
    ['Peers', row ? `${row.peers} connected${row.swarm_peers !== null ? `, ${row.swarm_peers} in the swarm` : ''}` : null],
    ['Seeding for', Number(t.seed_elapsed_secs) ? shortDuration(t.seed_elapsed_secs) : null],
    ['Added', row?.added_at ? dateTime(row.added_at) : null],
    ['Category', { movie: 'Film', series: 'Series', other: 'Other' }[row?.category] ?? null],
    ['Pieces', Number(t.piece_count) ? `${t.piece_count} × ${formatBytes(Number(t.piece_bytes))}` : 'Waiting for the metadata'],
    ['Finds peers through', t.private ? 'Trackers only: private torrent' : ['Trackers', t.dht && 'DHT', t.pex && 'peer exchange'].filter(Boolean).join(', ')],
    ['Speed limits', limits || 'None'],
    ['Client identity', identityOf(t.client_identity)],
    ['Priority', Number(t.priority) ? String(t.priority) : null],
    ['Seed only', row?.seed_only ? 'Yes: it checks and shares files already here' : null],
    ['Info hash', (Array.isArray(t.info_hashes) ? t.info_hashes : [t.id]).join('\n')],
    ['Save folder', copy],
  ]), sharedWith(t, row));
}

function trackers(t) {
  const now = Date.now();
  return table('Trackers', [['Tracker'], ['Status'], ['Seeders', 'num'], ['Leechers', 'num'], ['Last answer'], ['Next announce']],
    (Array.isArray(t.trackers) ? t.trackers : []).map((tracker) => {
      const [text, tone] = TRACKER_STATES[tracker.status] ?? [tracker.status, 'warn'];
      const next = Number(tracker.next_in_secs);
      return h('tr', {}, cell(tracker.host, 'mono'),
        h('td', { class: 'tx-tracker-state' }, h('span', { class: 'badge', dataset: { tone } }, text),
          tracker.error ? h('p', { class: 'hint bad' }, tracker.error) : null,
          tracker.warning ? h('p', { class: 'hint warn' }, tracker.warning) : null),
        cell(count(tracker.seeders), 'num'), cell(count(tracker.leechers), 'num'),
        cell(relativeTime(tracker.last_at) || '–'),
        cell(tracker.status === 'announcing' ? 'Now' : Number.isFinite(next) && tracker.next_in_secs !== undefined
          ? relativeTime((now / 1000) + next) : '–'));
    }), 'This torrent names no tracker: peers come from the DHT and peer exchange.');
}

function peers(t) {
  const from = Array.isArray(t.peers) ? t.peers : [];
  const to = Array.isArray(t.seeding_peers) ? t.seeding_peers : [];
  return h('div', { class: 'tx-peers' },
    h('h3', {}, 'Downloading from', h('small', {}, String(from.length))),
    table('Peers this transfer downloads from', [['Address'], ['Has', 'num'], ['Received', 'num'], ['State']], from.map((peer) => h('tr', {},
      cell(peer.address, 'mono'), cell(share(peer.progress), 'num'), cell(formatBytes(Number(peer.received_bytes) || 0), 'num'),
      cell(peer.downloading ? 'Sending' : peer.connected ? 'Connected' : 'Connecting', peer.downloading ? '' : 'quiet'))),
    t.running ? 'No peer connected yet.' : 'Peers appear here while the transfer downloads.'),
    h('h3', {}, 'Seeding to', h('small', {}, String(to.length))),
    table('Peers this transfer seeds to', [['Address'], ['Has', 'num'], ['Sent', 'num'], ['State']], to.map((peer) => h('tr', {},
      cell(peer.address, 'mono'), cell(share(peer.progress), 'num'), cell(formatBytes(Number(peer.sent_bytes) || 0), 'num'),
      cell(peer.uploading ? 'Receiving' : peer.interested ? 'Interested' : 'Connected', peer.uploading ? '' : 'quiet'))),
    'No peer is downloading from you right now. Peers connect when they need pieces you have.'));
}

function files(t) {
  return table('Files', [['File'], ['Size', 'num'], ['State']], (Array.isArray(t.files) ? t.files : []).map((file) => h('tr', {},
    cell(file.path, 'path'), cell(formatBytes(Number(file.size_bytes) || 0), 'num'),
    cell(file.selected === false ? 'Skipped' : file.verified ? 'Complete' : label('priority', file.priority ?? 'normal')))),
  'The file list arrives with the metadata.');
}

function paintHead() {
  const t = pane.transfer;
  const row = pane.row;
  $('.tx-pane-name', pane.el).textContent = row?.name || t?.name || row?.title || `Transfer ${pane.id.slice(0, 8)}`;
  const paused = t ? Boolean(t.paused) : Boolean(row?.paused);
  const removing = t?.message === 'Removing';
  $('[data-act="pause"]', pane.el).hidden = paused || removing;
  $('[data-act="resume"]', pane.el).hidden = !paused || removing;
  $('[data-act="recheck"]', pane.el).hidden = removing;
  $('[data-act="remove"]', pane.el).hidden = removing;
}

function paint() {
  if (!pane.el) return;
  if (!pane.id) {
    $('.tx-pane-name', pane.el).textContent = 'Details';
    for (const button of pane.el.querySelectorAll('.tx-pane-actions [data-act]:not([data-act="close"])')) button.hidden = true;
    pane.body.replaceChildren(h('p', { class: 'tx-pane-empty' }, 'Choose a transfer to see its trackers, peers and files.'));
    return;
  }
  paintHead();
  const body = pane.body;
  const scroll = body.scrollTop;
  if (pane.error) body.replaceChildren(h('p', { class: 'tx-pane-empty' }, pane.error));
  else if (!pane.transfer) body.replaceChildren(h('p', { class: 'tx-pane-empty' }, 'Reading this transfer…'));
  else body.replaceChildren({ general, trackers, peers, files }[pane.tab](pane.transfer, pane.row));
  body.scrollTop = scroll;
}

function receive({ detail }) {
  if (detail.topic !== pane.topic) return;
  // The same reading again changes nothing: the pane keeps its focus and any text chosen in it.
  const last = `${detail.status} ${JSON.stringify(detail.data)}`;
  if (last === pane.last) return;
  pane.last = last;
  if (detail.status === 200) { pane.transfer = detail.data; pane.error = ''; }
  else pane.error = /unknown/i.test(detail.data?.error ?? '') || detail.status === 404 ? 'This transfer is no longer here.' : detail.data?.error ?? 'This transfer could not be read.';
  paint();
}

function selectTab(key, focus) {
  pane.tab = key;
  for (const tab of $('.tx-tabs', pane.el).children) {
    const on = tab.dataset.tab === key;
    tab.setAttribute('aria-selected', String(on));
    tab.setAttribute('aria-pressed', String(on));
    tab.tabIndex = on ? 0 : -1;
    if (on && focus) tab.focus();
  }
  pane.body.setAttribute('aria-labelledby', `tx-tab-${key}`);
  paint();
}

function build() {
  const button = (act, name, text, className = 'secondary small') =>
    h('button', { type: 'button', class: className, dataset: { act }, title: text }, icon(name), h('span', {}, text));
  const tabs = h('div', { class: 'segmented tx-tabs', role: 'tablist', 'aria-label': 'Details' },
    TABS.map(([key, text]) => h('button', { type: 'button', role: 'tab', id: `tx-tab-${key}`, 'aria-controls': 'tx-pane-body', dataset: { tab: key } }, text)));
  pane.body = h('div', { id: 'tx-pane-body', class: 'tx-pane-body', role: 'tabpanel', tabindex: '0' });
  pane.el.replaceChildren(
    h('div', { class: 'tx-pane-head' },
      h('h2', { class: 'tx-pane-name' }),
      tabs,
      h('div', { class: 'tx-pane-actions' },
        button('pause', 'pause', 'Pause'), button('resume', 'play', 'Resume'), button('recheck', 'retry', 'Recheck'),
        button('remove', 'trash', 'Remove', 'secondary small removes'),
        h('button', { type: 'button', class: 'icon-button', dataset: { act: 'close' }, 'aria-label': 'Close the details', title: 'Close (I)' }, icon('close')))),
    pane.body);
  tabs.addEventListener('click', (event) => { const tab = event.target.closest('[data-tab]'); if (tab) selectTab(tab.dataset.tab); });
  tabs.addEventListener('keydown', (event) => {
    const index = TABS.findIndex(([key]) => key === pane.tab);
    const next = { ArrowRight: index + 1, ArrowLeft: index - 1 + TABS.length, Home: 0, End: TABS.length - 1 }[event.key];
    if (next === undefined) return;
    event.preventDefault();
    selectTab(TABS[next % TABS.length][0], true);
  });
  pane.el.addEventListener('click', (event) => {
    const target = event.target.closest('button[data-act]');
    if (!target || !pane.id) return;
    const action = target.dataset.act;
    if (action === 'close') { pane.hooks.close?.(); return; }
    if (action === 'remove') { pane.hooks.remove?.([pane.id]); return; }
    const id = pane.id;
    act(target, () => link.call('POST', `/api/transfers/${encodeURIComponent(id)}/${action}`, {}),
      { pause: 'Paused', resume: 'Resumed', recheck: 'Checking the files again' }[action]);
  });
  selectTab(pane.tab);
}

/** Wires the pane once: `close()` hides it, `remove(ids)` confirms a removal. */
export function setupPane(hooks) {
  pane.el = $('#tx-pane');
  pane.hooks = hooks;
  build();
  link.addEventListener('topic', receive);
}

/** Shows one transfer; `row` is what the table knows of it already. */
export function showInPane(id, row) {
  if (!id) { hidePane(); paint(); return; }
  // The table replaces a row only when it changed: only then is it drawn again.
  const changed = Boolean(row) && row !== pane.row;
  pane.row = row ?? pane.row;
  if (pane.id === id) { paintHead(); if (changed && pane.tab === 'general' && pane.transfer) paint(); return; }
  hidePane();
  pane.id = id;
  pane.row = row ?? null;
  pane.transfer = null;
  pane.error = '';
  pane.topic = `transfer:${id}`;
  link.watch(pane.topic);
  pane.body.scrollTop = 0;
  paint();
}

/** Stops reading the transfer on show. */
export function hidePane() {
  if (!pane.id) return;
  link.unwatch(pane.topic);
  pane.id = '';
  pane.topic = '';
  pane.transfer = null;
  pane.last = '';
}

export const paneId = () => pane.id;
export function paneTab(key) { if (TABS.some(([tab]) => tab === key)) selectTab(key); }
