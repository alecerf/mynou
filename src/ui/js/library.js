import { label, formatBytes, releaseDate, toneOf } from './format.js';
import { $, h, icon, reconcile } from './dom.js';
import { Motion } from './motion.js';
import { openDetail, act, toast, factList, skeleton } from './components.js';
import { link } from './link.js';
import { data, views, currentParam } from './store.js';
import { replaceAddress } from './router.js';
import { savedProfiles, profileLabel, forgetBindings } from './quality.js';
import { titleHref, parseTitle, artUrl, qualityTags } from './titles.js';
import { showTitle, refreshTitle, leaveTitle, titleElement } from './title.js';

// Library: every film and series, sorted, filtered and searched by the
// service, as posters or as a dense table. A title opens on its own page
// (title.js) at #library/movie/ID or #library/series/ID. The filters live in
// the address too (#library/?state=missing): a link, a reload or Back shows
// the same list, and coming back from a title finds the same place.

/** A media card: a typographic cover, the title, quality and state. The
    request page draws its catalog results with it. */
export function createMediaCard() {
  return h('article', { class: 'media-card' },
    h('button', { type: 'button', class: 'cover' }, h('span', { class: 'cover-index' }), h('span', { class: 'cover-title' }), h('span', { class: 'cover-mark', 'aria-hidden': 'true' }), h('span', { class: 'cover-open' }, icon('arrow'))),
    h('div', { class: 'media-caption' }, h('h3'), h('span', { class: 'year' })),
    h('div', { class: 'media-info' }, h('div', { class: 'quality' })),
    h('div', { class: 'media-state' }));
}

/** The tone of a cover; its title page opens on the same one. */
export const coverTone = (title) => toneOf(title, 8);

/** A typographic cover: the title on a quiet tone chosen from it, the year above. */
export function paintCover(el, title, index, year) {
  const cover = $('.cover', el);
  cover.dataset.tone = coverTone(title);
  cover.setAttribute('aria-label', `Open ${title}`);
  $('.cover-title', el).textContent = title;
  $('.cover-index', el).textContent = index;
  $('.cover-mark', el).textContent = Number(year) ? String(year) : '';
}

// ------------------------------------------------------------ the state --

const FILTERS = ['kind', 'q', 'state', 'profile', 'resolution', 'followed', 'on_disk'];
const SORTS = ['title', 'year', 'added', 'imported', 'size', 'quality'];
// Dates, sizes and quality read best newest and largest first.
const DESCENDING = new Set(['added', 'imported', 'size', 'quality']);
const PAGE = 120;
const SAVED = 'mynou.library';

const saved = (() => {
  try { return JSON.parse(localStorage.getItem(SAVED) ?? '{}') ?? {}; } catch { return {}; }
})();

/** What the list shows. The router sets `kind` for old #series links. */
export const libraryFilter = {
  kind: '', q: '', state: '', profile: '', resolution: '', followed: '', on_disk: '',
  sort: SORTS.includes(saved.sort) ? saved.sort : 'title',
  order: ['asc', 'desc'].includes(saved.order) ? saved.order : '',
  layout: saved.layout === 'table' ? 'table' : 'grid',
};

/** The layout and order outlive the visit; filters live in the address. */
function remember() {
  try {
    localStorage.setItem(SAVED, JSON.stringify({ layout: libraryFilter.layout, sort: libraryFilter.sort, order: libraryFilter.order }));
  } catch { /* a private window keeps them for this visit only */ }
}

const descending = () => (libraryFilter.order ? libraryFilter.order === 'desc' : DESCENDING.has(libraryFilter.sort));
const filtered = () => FILTERS.some((name) => libraryFilter[name]);

/** The filters and order as the service and the address read them. */
function query() {
  const params = new URLSearchParams();
  for (const name of FILTERS) if (libraryFilter[name]) params.set(name, libraryFilter[name]);
  if (libraryFilter.sort !== 'title') params.set('sort', libraryFilter.sort);
  if (libraryFilter.order) params.set('order', libraryFilter.order);
  return params;
}

/** The address of the list as it is now. */
const listAddress = () => {
  const params = query().toString();
  return params ? `#library/?${params}` : '#library';
};

/** Reads the filters an address holds. The router decodes the hash, so the
    raw one is read here, where a `&` or a `/` inside a search stays escaped. */
function readAddress() {
  const raw = location.hash;
  if (!raw.startsWith('#library/?')) return;
  const params = new URLSearchParams(raw.slice('#library/?'.length));
  for (const name of FILTERS) libraryFilter[name] = (params.get(name) ?? '').slice(0, 200);
  const sort = params.get('sort');
  libraryFilter.sort = SORTS.includes(sort) ? sort : 'title';
  const order = params.get('order');
  libraryFilter.order = ['asc', 'desc'].includes(order) ? order : '';
}

const list = {
  rows: [], matched: 0, total: 0, next: null, summary: null, check: null, free: null,
  key: null, loaded: false, loading: false, more: false, error: null, generation: 0,
  stamp: '', refreshed: 0, timer: 0, scroll: 0, returning: false, focus: null,
};
const selected = new Map();   // key -> row
let mode = '';                // what is on screen: 'list', 'title' or nothing
let left = '';                // what the router just left, during its render
let shownTitle = '';          // the address of the title on screen
let back = null;              // the way back from it

const keyOf = (row) => `${row.kind}:${row.id}`;
const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;

// --------------------------------------------------------------- reading --

/** Reads the list again, as many rows as were shown, or its next page. */
async function load({ more = false } = {}) {
  const params = query();
  const key = params.toString();
  if (more && (list.loading || list.next == null || key !== list.key)) return;
  const fresh = key !== list.key;
  const generation = ++list.generation;
  Object.assign(list, { loading: true, more, key });
  paintBusy();
  try {
    const rows = more ? [...list.rows] : [];
    // A refresh reads back what was shown, so the place on the page holds.
    const want = rows.length + (more || fresh ? PAGE : Math.max(PAGE, list.rows.length));
    let page = null;
    while (!page || (page.next != null && rows.length < want)) {
      params.set('offset', String(rows.length));
      params.set('limit', String(Math.min(500, want - rows.length)));
      page = await link.call('GET', `/api/library/titles?${params}`);
      if (generation !== list.generation) return;
      const titles = page.titles ?? [];
      rows.push(...titles);
      if (!titles.length) break;
    }
    // Rows that moved while pages were read appear once.
    const seen = new Set();
    Object.assign(list, {
      rows: rows.filter((row) => !seen.has(keyOf(row)) && seen.add(keyOf(row))),
      matched: page.matched ?? rows.length, total: page.total ?? 0, next: page.next ?? null,
      summary: page.summary ?? null, check: page.check ?? null, free: page.free_bytes ?? null,
      loaded: true, error: null, refreshed: Date.now(),
    });
    for (const row of list.rows) if (selected.has(keyOf(row))) selected.set(keyOf(row), row);
  } catch (error) {
    if (generation !== list.generation) return;
    list.error = error.message;
    if (more) toast(error.message, 'bad');
  } finally {
    if (generation === list.generation) {
      list.loading = false;
      list.more = false;
      if (mode === 'list') paintList();
    }
  }
}

/** The library changed: the list and the open page read it again, at most
    every few seconds and only while the page is seen. */
function changed() {
  const stamp = `${data.get('library')?.at ?? ''}:${data.get('series')?.at ?? ''}`;
  if (stamp === list.stamp) return;
  const first = !list.stamp;
  list.stamp = stamp;
  if (first) return;
  clearTimeout(list.timer);
  list.timer = setTimeout(function again() {
    if (document.hidden) { list.timer = setTimeout(again, 4000); return; }
    if (mode === 'title') refreshTitle();
    if (list.key !== null) load();
  }, Math.max(1500, 8000 - (Date.now() - list.refreshed)));
}

// -------------------------------------------------------------- painting --

/** Where the request of a film the library lacks stands: [text, tone]. */
function requested({ state, available_at: at }) {
  if (state === 'upcoming') return [at ? `Out ${releaseDate(at)}` : 'Not out yet', 'idle'];
  if (state === 'failed') return [label('job', 'failed'), 'bad'];
  if (state === 'waiting') return ['Waiting for disk space', 'warn'];
  return [label('job', state), state === 'wanted' ? 'warn' : 'accent'];
}

/** What a title needs first, in a few words: [text, tone]. */
function health(row) {
  if (row.requested) return row.excluded === 'title' ? ['Excluded', 'idle'] : requested(row.requested);
  if (row.damaged) return [plural(row.damaged, 'damaged file'), 'bad'];
  if (row.missing_files) return [row.missing_files === row.files ? 'File missing' : `${plural(row.missing_files, 'file')} missing`, 'bad'];
  if (row.busy === 'replacement') return ['Replacement on its way', 'accent'];
  if (row.busy === 'upgrade') return ['Upgrade on its way', 'accent'];
  if (row.busy === 'download') return [`Downloading ${plural(row.episodes?.downloading || 1, 'episode')}`, 'accent'];
  if (row.episodes?.missing) return [`${plural(row.episodes.missing, 'episode')} missing`, 'warn'];
  if (row.cutoff === 'below') return ['Below its profile\'s goal', 'warn'];
  if (row.excluded === 'title') return ['Excluded', ''];
  if (row.kind === 'series' && row.follow === 'none') return ['Not followed', ''];
  if (row.kind === 'series' && !row.files) return ['Nothing downloaded yet', ''];
  return ['', 'ok'];
}

/** The line under a title: its quality, or its episodes, and its size. */
function facts(row) {
  const parts = row.kind === 'series'
    ? [row.episodes ? `${row.episodes.have}/${row.episodes.total} episodes` : null]
    : qualityTags(row).slice(0, 2);
  if (row.size_bytes) parts.push(formatBytes(row.size_bytes));
  return parts.filter(Boolean);
}

function seasonBar(row) {
  const e = row.episodes;
  if (!e?.total) return null;
  const share = (n) => `${(100 * Math.max(0, n)) / e.total}%`;
  return h('span', { class: 'season-bar', 'aria-hidden': 'true' },
    h('span', { class: 'have', style: `width: ${share(e.have)}` }),
    h('span', { class: 'coming', style: `width: ${share(e.downloading)}` }),
    h('span', { class: 'missing', style: `width: ${share(e.missing - e.downloading)}` }));
}

/** A poster served by Mynou, asked for only once it nears the screen. */
function poster(row, className) {
  const url = row.tmdb_id != null && (row.kind === 'movie' || row.kind === 'series') ? artUrl(row.kind, row.tmdb_id) : null;
  if (!url) return null;
  const img = h('img', { class: className, alt: '', loading: 'lazy', decoding: 'async', src: url });
  img.addEventListener('load', () => img.parentElement?.classList.add('has-art'), { once: true });
  img.addEventListener('error', () => { img.hidden = true; }, { once: true });
  return img;
}

/** Gives a reused cover or thumbnail the poster of `row`. */
function paintArt(el, row, className) {
  const art = `${row.kind}:${row.tmdb_id}`;
  if (el.dataset.art === art) return;
  el.dataset.art = art;
  el.dataset.tone = coverTone(row.title || 'Untitled');
  el.classList.remove('has-art');
  el.querySelector(`.${className}`)?.remove();
  const img = poster(row, className);
  if (img) el.prepend(img);
}

function createCard() {
  return h('article', { class: 'media-card title-card' },
    h('a', { class: 'title-open', tabindex: '-1', 'aria-describedby': 'library-keys' },
      h('span', { class: 'cover', 'aria-hidden': 'true' }, h('span', { class: 'cover-mark' }), h('span', { class: 'cover-title' })),
      h('span', { class: 'media-caption' }, h('span', { class: 'name' }), h('span', { class: 'year' })),
      h('span', { class: 'media-info' }),
      h('span', { class: 'media-state' })),
    h('label', { class: 'pick' }, h('input', { type: 'checkbox', tabindex: '-1' })));
}

function updateCard(el, row) {
  el._row = row;
  el.classList.toggle('is-requested', Boolean(row.requested));
  const name = row.title || 'Untitled';
  $('.title-open', el).href = titleHref(row.kind, row.id) ?? '#library';
  paintArt($('.cover', el), row, 'cover-art');
  $('.cover-title', el).textContent = name;
  $('.cover-mark', el).textContent = row.kind === 'series' ? 'Series' : '';
  $('.name', el).textContent = name;
  $('.year', el).textContent = Number(row.year) ? String(row.year) : '';
  const bar = row.kind === 'series' ? seasonBar(row) : null;
  const told = facts(row);
  const info = $('.media-info', el);
  info.replaceChildren(h('span', { class: 'quality' }, told.map((t) => h('span', {}, t))), ...(bar ? [bar] : []));
  info.hidden = !told.length && !bar;
  const [text, tone] = health(row);
  const state = $('.media-state', el);
  state.textContent = text;
  state.dataset.tone = tone;
  state.hidden = !text;
  paintPick(el);
}

function createRow() {
  return h('tr', {},
    h('td', { class: 'pick' }, h('input', { type: 'checkbox', tabindex: '-1' })),
    h('th', { scope: 'row', class: 'title-cell' }, h('a', { class: 'title-open', tabindex: '-1', 'aria-describedby': 'library-keys' }, h('span', { class: 'thumb', 'aria-hidden': 'true' }), h('span', { class: 'name' }))),
    h('td', { class: 'year' }),
    h('td', { class: 'quality-cell' }),
    h('td', { class: 'num size' }),
    h('td', { class: 'episodes' }),
    h('td', { class: 'profile' }),
    h('td', { class: 'state' }),
    h('td', { class: 'added' }));
}

const day = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium' });

function updateRow(el, row) {
  el._row = row;
  $('.title-open', el).href = titleHref(row.kind, row.id) ?? '#library';
  paintArt($('.thumb', el), row, 'thumb-art');
  $('.name', el).textContent = row.title || 'Untitled';
  $('.year', el).textContent = Number(row.year) ? String(row.year) : '';
  $('.quality-cell', el).replaceChildren(h('span', { class: 'quality' }, qualityTags(row).map((t) => h('span', {}, t))));
  $('.size', el).textContent = row.size_bytes ? formatBytes(row.size_bytes) : '–';
  $('.episodes', el).replaceChildren(...(row.episodes ? [`${row.episodes.have}/${row.episodes.total}`, seasonBar(row)].filter(Boolean) : []));
  $('.profile', el).textContent = row.profile ?? '';
  const [text, tone] = health(row);
  const state = $('.state', el);
  state.textContent = text || 'Complete';
  state.dataset.tone = tone;
  const added = Number(row.added_at) * 1000;
  $('.added', el).textContent = added ? day.format(added) : '';
  paintPick(el);
}

/** The selection box of a card or row, drawn from the selection. */
function paintPick(el) {
  const row = el._row;
  const box = $('.pick input', el);
  box.checked = selected.has(keyOf(row));
  box.setAttribute('aria-label', `Select ${row.title || 'this title'}`);
  el.classList.toggle('is-selected', box.checked);
}

const container = () => (libraryFilter.layout === 'table' ? $('#library-rows') : $('#library-items'));

function paintBusy() {
  const waiting = list.loading && !list.more;
  container().setAttribute('aria-busy', String(waiting));
  $('#library-filter').closest('.filter-search').classList.toggle('busy', waiting && list.loaded);
}

/** The whole library at a glance; a figure that names a state filters on it. */
function paintSummary() {
  const s = list.summary;
  const strip = $('#library-summary');
  strip.hidden = !s;
  if (!s) return;
  const free = list.free ?? {};
  const disks = [...new Set([free.movies, free.series].filter((n) => Number.isFinite(n)))];
  const tiles = [
    ['', 'Titles', s.titles, `${plural(s.movies, 'film')} · ${s.series} series`],
    [null, 'On disk', formatBytes(s.size_bytes), disks.length ? `${disks.map(formatBytes).join(' · ')} free` : plural(s.files, 'file')],
    ['damaged', 'Damaged', s.damaged, s.damaged_files ? plural(s.damaged_files, 'file') : 'None found'],
    ['missing', 'Missing', s.missing, [s.missing_files && plural(s.missing_files, 'file'), s.missing_episodes && plural(s.missing_episodes, 'episode')].filter(Boolean).join(' · ') || 'Nothing'],
    ['upgrade', 'Below goal', s.upgradable, 'Upgrades are looked for'],
    ['busy', 'In progress', s.busy, 'Downloads and upgrades'],
    ['wanted', 'Wanted', s.wanted, 'Not found or not out yet'],
  ];
  strip.replaceChildren(...tiles.map(([state, term, value, note]) => {
    const tone = (state === 'damaged' || state === 'missing') && Number(value) ? 'bad' : '';
    const body = [h('span', { class: 'stat-term' }, term), h('strong', { class: 'stat-value', dataset: { tone } }, String(value)), h('span', { class: 'stat-note' }, note)];
    if (state === null) return h('div', { class: 'library-stat' }, body);
    const on = state ? libraryFilter.state === state : !filtered();
    return h('button', { type: 'button', class: 'library-stat', dataset: { state }, 'aria-pressed': String(on) }, body);
  }));
}

function paintControls() {
  const s = list.summary;
  for (const tab of $('#library-tabs').children) {
    tab.setAttribute('aria-pressed', String(tab.dataset.kind === libraryFilter.kind));
    const count = { '': s?.titles, movie: s?.movies, series: s?.series }[tab.dataset.kind];
    $('span', tab).textContent = count == null ? '' : String(count);
  }
  for (const select of document.querySelectorAll('#library-filters [data-filter]')) {
    const value = libraryFilter[select.dataset.filter];
    if (select.value !== value) select.value = value;
  }
  const order = $('#library-order');
  const down = descending();
  order.replaceChildren(icon(down ? 'down' : 'up'));
  order.setAttribute('aria-label', down ? 'Descending: change to ascending' : 'Ascending: change to descending');
  order.title = down ? 'Descending' : 'Ascending';
  const input = $('#library-filter');
  if (document.activeElement !== input && input.value !== libraryFilter.q) input.value = libraryFilter.q;
  $('#library-reset').hidden = !FILTERS.some((name) => name !== 'kind' && libraryFilter[name]);
  for (const toggle of $('#view-library .view-toggle').children) toggle.setAttribute('aria-pressed', String(toggle.dataset.layout === libraryFilter.layout));
  for (const th of document.querySelectorAll('#library-table th[data-sort]')) {
    if (th.dataset.sort === libraryFilter.sort) th.setAttribute('aria-sort', down ? 'descending' : 'ascending'); else th.removeAttribute('aria-sort');
  }
  $('#library-check').hidden = !['listing', 'running'].includes(list.check?.state);
}

function paintList() {
  paintControls();
  paintSummary();
  paintBusy();
  const table = libraryFilter.layout === 'table';
  const grid = $('#library-items');
  const rows = $('#library-rows');
  grid.hidden = table;
  $('#library-table').hidden = !table;
  (table ? grid : rows).replaceChildren();
  const target = table ? rows : grid;
  const more = $('#library-more');
  more.hidden = list.next == null;
  more.textContent = list.loading && list.more ? 'Loading…' : `Show more (${list.rows.length} of ${list.matched})`;
  $('#library-meta').textContent = list.loaded && !list.error && filtered() ? plural(list.matched, 'title matches', 'titles match') : '';
  const empty = $('#library-empty');
  if (!list.loaded || !list.rows.length) {
    target.replaceChildren();
    empty.hidden = false;
    if (!list.loaded) {
      empty.replaceChildren(list.error ? h('p', { class: 'empty' }, list.error) : skeleton('cards', 12));
    } else {
      const nothing = !list.total;
      empty.replaceChildren(h('div', { class: 'empty' },
        h('p', {}, list.error ?? (nothing ? 'Nothing in the library yet. A title shows here as soon as it is requested.' : 'No title matches these filters.')),
        nothing ? h('a', { class: 'secondary', href: '#requests' }, icon('requests'), 'Request a title')
          : h('button', { type: 'button', class: 'secondary', onclick: clearFilters }, 'Clear the filters')));
    }
    paintBulk();
    return;
  }
  empty.hidden = true;
  const before = table ? null : Motion.beforeLayout(grid);
  reconcile(target, list.rows, keyOf, table ? createRow : createCard, table ? updateRow : updateCard);
  if (before) Motion.afterLayout(grid, before);
  rove(target);
  paintBulk();
}

// ------------------------------------------------------------- keyboard --

/** One title of the list takes the Tab key; the arrows move between them. */
function rove(within) {
  const links = [...within.querySelectorAll('.title-open')];
  const current = links.find((a) => a.closest('[data-key]').dataset.key === list.focus) ?? links[0];
  for (const a of links) a.tabIndex = a === current ? 0 : -1;
}

/** How many cards a row of the grid holds, from where they sit. */
function columns(links) {
  if (libraryFilter.layout === 'table' || links.length < 2) return 1;
  const top = links[0].getBoundingClientRect().top;
  const next = links.findIndex((a) => a.getBoundingClientRect().top > top + 4);
  return next < 0 ? links.length : next;
}

function move(event) {
  const current = event.target.closest('.title-open');
  if (!current || event.altKey || event.ctrlKey || event.metaKey) return;
  if (event.key === ' ') {
    event.preventDefault();
    pick(current.closest('[data-key]'), !selected.has(keyOf(current.closest('[data-key]')._row)), event.shiftKey);
    return;
  }
  const links = [...container().querySelectorAll('.title-open')];
  const index = links.indexOf(current);
  const across = columns(links);
  const grid = libraryFilter.layout !== 'table';
  const step = { ArrowRight: grid ? 1 : 0, ArrowLeft: grid ? -1 : 0, ArrowDown: across, ArrowUp: -across,
    PageDown: across * 4, PageUp: -across * 4, Home: -index, End: links.length - 1 - index }[event.key];
  if (!step || index < 0) return;
  event.preventDefault();
  const next = links[Math.max(0, Math.min(links.length - 1, index + step))];
  for (const a of links) a.tabIndex = a === next ? 0 : -1;
  list.focus = next.closest('[data-key]').dataset.key;
  next.focus({ preventScroll: true });
  next.scrollIntoView({ block: 'nearest' });
  // Near the end of what is shown, the next page comes.
  if (links.indexOf(next) >= links.length - across * 3) load({ more: true });
}

// ------------------------------------------------------------- selection --

let lastPicked = null;
/** Selects a title for the bulk actions, or unselects it; with Shift, the
    titles between it and the one picked before too. */
function pick(el, on, range) {
  const row = el?._row;
  if (!row) return;
  const from = range && lastPicked ? list.rows.findIndex((r) => keyOf(r) === lastPicked) : -1;
  const here = list.rows.indexOf(row);
  const run = from >= 0 && here >= 0 ? list.rows.slice(Math.min(from, here), Math.max(from, here) + 1) : [row];
  for (const r of run) { if (on) selected.set(keyOf(r), r); else selected.delete(keyOf(r)); }
  lastPicked = keyOf(row);
  for (const item of el.parentElement.children) if (item._row) paintPick(item);
  paintBulk();
}

function paintBulk() {
  const bar = $('#library-bulk');
  const count = selected.size;
  const was = !bar.hidden;
  bar.hidden = !count;
  if (count && !was) Motion.pop(bar);
  $('#library-bulk-count').textContent = `${plural(count, 'title')} selected`;
  const shown = list.rows.filter((row) => selected.has(keyOf(row))).length;
  const all = $('#library-pick-all');
  all.checked = shown > 0 && shown === list.rows.length;
  all.indeterminate = shown > 0 && shown < list.rows.length;
  const every = $('#library-bulk-all');
  every.hidden = !list.rows.length || shown === list.rows.length;
  every.textContent = `Select the ${list.rows.length} shown`;
}

function selectShown(on) {
  for (const row of list.rows) { if (on) selected.set(keyOf(row), row); else selected.delete(keyOf(row)); }
  for (const item of container().children) if (item._row) paintPick(item);
  paintBulk();
}

// --------------------------------------------------------- bulk actions --

/** The selected films and series with a TMDB identity, as the controls name them. */
function selectedTitles() {
  const titles = [];
  let left = 0;
  for (const row of selected.values()) {
    if (row.tmdb_id == null || !['movie', 'series'].includes(row.kind)) { left += 1; continue; }
    titles.push({ kind: row.kind, tmdb_id: Number(row.tmdb_id), title: String(row.title ?? '').trim().slice(0, 200), year: Number(row.year) || 0 });
  }
  if (!titles.length) toast('None of these titles has a TMDB identity', 'bad');
  return { titles, note: left ? `; ${plural(left, 'title')} without a TMDB identity left out` : '' };
}

const batches = (items, size = 200) => Array.from({ length: Math.ceil(items.length / size) }, (_, i) => items.slice(i * size, (i + 1) * size));

/** Gives every selected title a profile, or the default one again. Nothing
    downloaded changes; the next searches and upgrade checks use it. */
async function bulkProfile(select) {
  const choice = select.value;
  select.value = '';
  if (!choice) return;
  const { titles, note } = selectedTitles();
  if (!titles.length) return;
  const profile = choice === '__default' ? null : choice;
  select.disabled = true;
  try {
    for (const batch of batches(titles)) {
      const body = { action: profile ? 'set' : 'clear', titles: batch.map(({ kind, tmdb_id }) => ({ kind, tmdb_id })), ...(profile ? { profile } : {}) };
      const plan = await link.call('POST', '/api/title-profiles/control', body);
      await link.call('POST', '/api/title-profiles/control', { ...body, apply: true, plan_id: plan.plan_id });
    }
    forgetBindings();
    toast(`${profile ? 'Profile set' : 'Default profile back'} for ${plural(titles.length, 'title')}${note}`);
    load();
  } catch (error) {
    toast(error.message, 'bad');
  } finally {
    select.disabled = false;
  }
}

/** Excludes the selected titles, or lifts their exclusion. No file is touched. */
function bulkExclude(button, excluded) {
  const { titles, note } = selectedTitles();
  if (!titles.length) return;
  act(button, async () => {
    let cancelled = 0;
    for (const batch of batches(titles)) {
      const items = batch.map(({ kind, tmdb_id, title, year }) => ({ kind, tmdb_id, ...(excluded && title ? { title } : {}), ...(excluded && year ? { year } : {}) }));
      const reply = await link.call('POST', '/api/exclusions/control', { action: excluded ? 'add' : 'remove', items });
      cancelled += Number(reply.requests?.cancelled) || 0;
    }
    toast(excluded ? `${plural(titles.length, 'title')} excluded${cancelled ? `, ${plural(cancelled, 'request')} cancelled` : ''}. No file was touched${note}`
      : `Exclusion lifted for ${plural(titles.length, 'title')}${note}`);
    load();
  });
}

/** Checks the files of the selected titles for damage. */
function bulkCheck(button) {
  const { titles, note } = selectedTitles();
  if (!titles.length) return;
  if (titles.length > 200) { toast('A check takes 200 titles at most: select fewer, or check the whole library', 'bad'); return; }
  act(button, async () => {
    const items = titles.map(({ kind, tmdb_id, title, year }) => ({ kind, tmdb_id, ...(title ? { title } : {}), ...(year ? { year } : {}) }));
    await link.call('POST', '/api/library/check/control', { action: 'start', titles: items });
    toast(`Checking ${plural(titles.length, 'title')}: follow it in Damaged files${note}`);
    load();
  });
}

// ---------------------------------------------------------------- wiring --

function setFilter(name, value) {
  if (libraryFilter[name] === value) return;
  libraryFilter[name] = value;
  if (name === 'sort') libraryFilter.order = '';
  if (name === 'sort' || name === 'order') remember();
  replaceAddress(listAddress());
  list.focus = null;
  // A new list starts at its top, below the filters.
  const top = $('#library-filters').getBoundingClientRect().top + scrollY - 96;
  if (scrollY > top) scrollTo({ top, behavior: 'instant' });
  load();
}

function clearFilters() {
  for (const name of FILTERS) if (name !== 'kind') libraryFilter[name] = '';
  replaceAddress(listAddress());
  load();
}

async function fillProfiles() {
  try {
    const selection = await savedProfiles();
    const options = Object.entries(selection.profiles ?? {}).map(([name, profile]) => h('option', { value: name }, profileLabel(name, profile)));
    const filter = $('#library-filters [data-filter="profile"]');
    filter.replaceChildren(h('option', { value: '' }, 'Any profile'), ...options.map((o) => o.cloneNode(true)));
    filter.value = libraryFilter.profile;
    $('#library-bulk-profile').replaceChildren(h('option', { value: '' }, 'Set the profile…'), h('option', { value: '__default' }, 'Default profile'), ...options);
  } catch { /* the menus keep their first choice */ }
}

function upgradeReport(report) {
  const entries = report.entries ?? [];
  const skipped = report.skipped ?? {};
  const named = (id) => list.rows.find((row) => row.job_id === id)?.title;
  openDetail('Upgrade check',
    factList([
      ['Checked', report.checked], ['Queued', report.queued],
      ['Not watched', Number(skipped.unmonitored) || null], ['Release not recorded', Number(skipped.baseline_required) || null],
      ['Not supported', Number(skipped.unsupported_kind) || null],
      ['Limit', report.limited ? 'More entries remain for the next check' : null],
    ]),
    entries.length ? h('ol', { class: 'events' }, entries.map((entry) => h('li', {},
      h('span', {}, named(entry.job_id) ?? String(entry.job_id ?? '').slice(0, 8)),
      h('span', {}, [label('upgrade', entry.action), entry.candidate_title].filter(Boolean).join(' · '))))) : null);
}

/** Closes the menu of the library's other tools. */
function closeTools() {
  const menu = $('#library-tools');
  if (menu.matches(':popover-open')) menu.hidePopover();
}

/** The library's other tools open in a menu under their button. It closes
    when a page is chosen, when the page scrolls or the window changes size,
    and when the library is left. */
function toolsMenu() {
  const menu = $('#library-tools');
  const button = $('#library-tools-button');

  menu.addEventListener('toggle', (event) => {
    const open = event.newState === 'open';
    button.dataset.open = String(open);
    if (open) {
      const box = button.getBoundingClientRect();
      menu.style.top = `${Math.round(box.bottom + 6)}px`;
      menu.style.right = `${Math.max(8, Math.round(document.documentElement.clientWidth - box.right))}px`;
      addEventListener('scroll', closeTools, { passive: true });
      addEventListener('resize', closeTools);
    } else {
      removeEventListener('scroll', closeTools);
      removeEventListener('resize', closeTools);
    }
  });
  menu.addEventListener('click', (event) => { if (event.target.closest('a')) closeTools(); });
}

views.library = {
  init() {
    toolsMenu();
    $('#check-upgrades').addEventListener('click', (e) =>
      act(e.currentTarget, async () => { const report = await link.call('POST', '/api/upgrades', {}); closeTools(); upgradeReport(report); load(); }));
    $('#library-tabs').addEventListener('click', (event) => {
      const button = event.target.closest('button');
      if (button) setFilter('kind', button.dataset.kind);
    });
    let typing = 0;
    $('#library-filter').addEventListener('input', (event) => {
      clearTimeout(typing);
      typing = setTimeout(() => setFilter('q', event.target.value.trim().slice(0, 200)), 150);
    });
    $('#library-filters').addEventListener('change', (event) => {
      const name = event.target.dataset.filter;
      if (name) setFilter(name, event.target.value);
    });
    $('#library-order').addEventListener('click', () => setFilter('order', descending() ? 'asc' : 'desc'));
    $('#library-reset').addEventListener('click', clearFilters);
    $('#library-summary').addEventListener('click', (event) => {
      const button = event.target.closest('button[data-state]');
      if (!button) return;
      if (!button.dataset.state) { clearFilters(); return; }
      setFilter('state', libraryFilter.state === button.dataset.state ? '' : button.dataset.state);
    });
    $('#view-library .view-toggle').addEventListener('click', (event) => {
      const button = event.target.closest('button');
      if (!button || button.dataset.layout === libraryFilter.layout) return;
      libraryFilter.layout = button.dataset.layout;
      remember();
      paintList();
    });
    $('#library-table thead').addEventListener('click', (event) => {
      const th = event.target.closest('th[data-sort]');
      if (!th || !event.target.closest('button')) return;
      if (th.dataset.sort === libraryFilter.sort) setFilter('order', descending() ? 'asc' : 'desc');
      else setFilter('sort', th.dataset.sort);
    });
    $('#library-pick-all').addEventListener('change', (event) => selectShown(event.target.checked));
    let shifted = false;
    for (const within of [$('#library-items'), $('#library-rows')]) {
      within.addEventListener('keydown', move);
      within.addEventListener('focusin', (event) => {
        const item = event.target.closest('[data-key]');
        if (item && event.target.closest('.title-open')) { list.focus = item.dataset.key; rove(within); }
      });
      // The box has turned already; the selection follows it.
      within.addEventListener('change', (event) => {
        const box = event.target.closest('.pick input');
        if (box) pick(box.closest('[data-key]'), box.checked, shifted);
      });
    }
    addEventListener('pointerdown', (event) => { shifted = event.shiftKey; }, true);
    addEventListener('keydown', (event) => {
      shifted = event.shiftKey;
      if (event.key === 'Escape' && selected.size && mode === 'list' && !$('#detail').open) {
        selected.clear();
        selectShown(false);
      }
    }, true);
    $('#library-more').addEventListener('click', () => load({ more: true }));
    // The next page comes as the end of the list nears the screen.
    if (typeof IntersectionObserver === 'function') {
      new IntersectionObserver((entries) => {
        if (entries.some((e) => e.isIntersecting) && mode === 'list') load({ more: true });
      }, { rootMargin: '900px 0px' }).observe($('#library-more'));
    }
    $('#library-bulk-profile').addEventListener('change', (event) => bulkProfile(event.target));
    $('#library-bulk').addEventListener('click', (event) => {
      const button = event.target.closest('button[data-bulk]');
      if (!button) return;
      const action = button.dataset.bulk;
      if (action === 'exclude') bulkExclude(button, true);
      else if (action === 'include') bulkExclude(button, false);
      else if (action === 'check') bulkCheck(button);
      else if (action === 'all') selectShown(true);
      else if (action === 'clear') { selected.clear(); lastPicked = null; selectShown(false); }
    });
    fillProfiles();
  },
  leave() {
    closeTools();
    if (mode === 'list') list.scroll = scrollY;
    if (mode === 'title') leaveTitle();
    left = mode;
    mode = '';
    shownTitle = '';
    // The router renders the next page at once: only that render reads `left`.
    queueMicrotask(() => { left = ''; });
  },
  page() {
    return mode === 'title' ? titleElement() : $('#library-list');
  },
  render() {
    changed();
    const param = currentParam();
    const target = parseTitle(param);
    $('#library-list').hidden = Boolean(target);
    $('#library-title').hidden = !target;
    if (target) {
      if (shownTitle !== param) {
        // Opened from the list, the way back is Back itself: the list
        // returns with its filters, at the same place.
        const fromList = left === 'list';
        back = { href: listAddress(), run: fromList ? () => history.back() : null };
        if (fromList) list.returning = true;
        shownTitle = param;
      }
      mode = 'title';
      showTitle($('#library-title'), target, back);
      return;
    }
    const arriving = mode !== 'list';
    mode = 'list';
    if (!arriving) return;
    if (param.startsWith('?')) readAddress();
    // An old link names a kind, a plain link the list as it was: the address says which.
    if (location.hash !== listAddress() && (location.hash === '#library' || location.hash.startsWith('#library/?'))) replaceAddress(listAddress());
    const stale = list.key !== query().toString();
    if (stale || (!list.loaded && !list.loading)) load();
    paintList();
    if (left === 'title' && list.returning && !stale) {
      const top = list.scroll;
      // The router puts a new page at its top after this render.
      requestAnimationFrame(() => scrollTo({ top, behavior: 'instant' }));
    }
    list.returning = false;
  },
};
