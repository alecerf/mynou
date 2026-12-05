import { dateTime } from './format.js';
import { $, h, icon, reconcile } from './dom.js';
import { act, toast, skeleton } from './components.js';
import { link } from './link.js';
import { data, views, currentView, itemsOf } from './store.js';

// Exclusions: films, series, seasons and episodes Mynou never fetches,
// whoever asks for them. Excluding deletes nothing and stops no sharing;
// lifting an exclusion brings back what was asked, without asking again.

const KINDS = { movie: 'Film', series: 'Series', season: 'Season', episode: 'Episode' };
const numbered = (kind) => kind === 'season' || kind === 'episode';

/** One key per exclusion, the way the service writes its page cursors. */
export const keyOf = (scope) => [scope.kind, Number(scope.tmdb_id),
  ...(numbered(scope.kind) ? [Number(scope.season)] : []),
  ...(scope.kind === 'episode' ? [Number(scope.episode)] : [])].join(':');

/** The exclusion that covers `scope` in `rows`, the widest first: an episode
    is excluded with its season or its series. */
export function covering(rows, scope) {
  if (!rows) return null;
  const id = Number(scope.tmdb_id);
  if (scope.kind === 'movie') return rows.get(keyOf({ kind: 'movie', tmdb_id: id })) ?? null;
  return rows.get(keyOf({ kind: 'series', tmdb_id: id }))
    ?? (numbered(scope.kind) ? rows.get(keyOf({ kind: 'season', tmdb_id: id, season: scope.season })) : null)
    ?? (scope.kind === 'episode' ? rows.get(keyOf(scope)) : null)
    ?? null;
}

// The exclusions of each film or series, read once: `movie:7` -> Promise<Map<key, row>>.
const titles = new Map();
const list = { rows: [], next: null, total: null, loading: false, loaded: false, error: null };

/** Every exclusion of a film, or of a series with its seasons and episodes. */
export function titleExclusions(kind, tmdbId) {
  const key = `${kind}:${Number(tmdbId)}`;
  if (!titles.has(key)) {
    const read = (async () => {
      const found = new Map();
      let after = null;
      for (let pages = 0; pages < 100; pages += 1) {
        const query = `kind=${kind}&tmdb_id=${Number(tmdbId)}&limit=200${after ? `&after=${encodeURIComponent(after)}` : ''}`;
        const page = await link.call('GET', `/api/exclusions?${query}`);
        for (const row of page.exclusions ?? []) found.set(keyOf(row), row);
        after = page.next;
        if (!after) break;
      }
      return found;
    })();
    // A list that could not be read is asked for again next time.
    read.catch(() => titles.delete(key));
    titles.set(key, read);
  }
  return titles.get(key);
}

const count = (n, one, many) => `${n} ${n === 1 ? one : many}`;

/** What an exclusion change did to the requests, in a sentence. */
function outcome(reply, excluded) {
  const requests = reply.requests ?? {};
  if (excluded) {
    const parts = [
      Number(requests.cancelled) && `${count(Number(requests.cancelled), 'request', 'requests')} cancelled`,
      Number(requests.held) && `${count(Number(requests.held), 'download', 'downloads')} kept but never added`,
    ].filter(Boolean);
    return `Excluded${parts.length ? `: ${parts.join(', ')}` : ''}. No file was touched`;
  }
  const back = Number(requests.restored);
  return back ? `Exclusion lifted: ${count(back, 'request is', 'requests are')} back` : 'Exclusion lifted';
}

/** Excludes a title, or lifts its exclusion. `scope` is { kind, tmdb_id,
    season?, episode?, title?, year? }. Every list read before is read again. */
export async function setExcluded(scope, excluded) {
  const item = { kind: scope.kind, tmdb_id: Number(scope.tmdb_id) };
  if (numbered(scope.kind)) item.season = Number(scope.season);
  if (scope.kind === 'episode') item.episode = Number(scope.episode);
  if (excluded && String(scope.title ?? '').trim()) item.title = String(scope.title).trim().slice(0, 200);
  if (excluded && Number(scope.year)) item.year = Number(scope.year);
  const reply = await link.call('POST', '/api/exclusions/control', { action: excluded ? 'add' : 'remove', items: [item] });
  titles.clear();
  list.loaded = false;
  toast(outcome(reply, excluded));
  return reply;
}

/** What a button names: this film, this series, season 2, S01E04. */
function named(scope) {
  if (scope.kind === 'movie') return 'this film';
  if (scope.kind === 'series') return 'this series';
  if (scope.kind === 'season') return Number(scope.season) ? `season ${scope.season}` : 'the specials';
  return `S${String(scope.season).padStart(2, '0')}E${String(scope.episode).padStart(2, '0')}`;
}

/** A button that excludes a title, or lifts its exclusion. `rows` is the
    exclusion list of its film or series; `changed` runs after a change. A
    season or an episode excluded with its series says so and changes nothing. */
export function exclusionButton(scope, rows, changed, { compact = false } = {}) {
  const found = covering(rows, scope);
  const own = found && keyOf(found) === keyOf(scope);
  const inherited = found && !own;
  const text = inherited ? `Excluded with its ${found.kind === 'series' ? 'series' : 'season'}`
    : own ? `Lift the exclusion of ${named(scope)}` : `Exclude ${named(scope)}`;
  const button = h('button', {
    type: 'button',
    class: compact ? 'icon-button' : 'secondary',
    disabled: Boolean(inherited),
    title: text,
    'aria-label': text,
    'aria-pressed': String(Boolean(found)),
  }, icon(own ? 'retry' : 'block'), compact ? null : h('span', {}, text));
  button.addEventListener('click', () => act(button, async () => {
    await setExcluded(scope, !own);
    await changed?.();
  }));
  return button;
}

/** "The film X" from "the film X": the service writes labels to sit in a sentence. */
const capital = (text) => String(text ?? '').replace(/^./, (c) => c.toUpperCase());

async function load(more = false) {
  if (list.loading) return;
  list.loading = true;
  list.error = null;
  try {
    const after = more ? list.next : null;
    const page = await link.call('GET', `/api/exclusions?limit=100${after ? `&after=${encodeURIComponent(after)}` : ''}`);
    list.rows = more ? [...list.rows, ...(page.exclusions ?? [])] : page.exclusions ?? [];
    list.next = page.next;
    list.total = Number(page.total) || 0;
    list.loaded = true;
  } catch (error) {
    list.error = error.message;
  } finally {
    list.loading = false;
    if (currentView() === 'exclusions') views.exclusions.render();
  }
}

function createRow() {
  return h('li', { class: 'row' },
    h('span', { class: 'row-state', dataset: { tone: '' } }, icon('block')),
    h('div', { class: 'open' }, h('span', { class: 'title' }), h('span', { class: 'sub' })),
    h('div', { class: 'buttons' },
      h('span', { class: 'badge' }),
      h('button', { type: 'button', class: 'secondary small', dataset: { act: 'lift' } }, icon('retry'), h('span', {}, 'Lift'))));
}

/** A requester as people know them: a Plex friend by name, an account by its ID. */
function requesterName(id) {
  const friend = itemsOf(data.get('requesters')?.data?.plex?.friends)
    .find((f) => f.id === id || `plex-${f.id}` === id);
  return friend?.name || friend?.username || id;
}

function updateRow(el, row) {
  $('.title', el).textContent = capital(row.label);
  const requests = Number(row.requests) || 0;
  const who = itemsOf(row.requesters).map(requesterName).join(', ');
  $('.sub', el).textContent = [
    requests ? `${count(requests, 'request', 'requests')} from friends held back${who ? ` (${who})` : ''}` : 'No friend asks for it',
    dateTime(row.created_at) && `excluded ${dateTime(row.created_at)}`,
  ].filter(Boolean).join(' · ');
  $('.badge', el).textContent = KINDS[row.kind] ?? row.kind;
  const button = $('[data-act="lift"]', el);
  button.setAttribute('aria-label', `Lift the exclusion of ${row.label}`);
  button.title = 'Lift the exclusion: what was asked comes back';
  el._row = row;
}

views.exclusions = {
  init() {
    $('#exclusions-refresh').addEventListener('click', (event) => act(event.currentTarget, () => load()));
    $('#exclusions-more').addEventListener('click', (event) => act(event.currentTarget, () => load(true)));
    $('#exclusions-items').addEventListener('click', (event) => {
      const button = event.target.closest('[data-act="lift"]');
      const row = button?.closest('li')?._row;
      if (!row) return;
      act(button, async () => { await setExcluded(row, false); await load(); });
    });
  },
  render() {
    if (!list.loaded && !list.loading && !list.error) { load(); }
    const items = $('#exclusions-items');
    const meta = $('#exclusions-meta');
    $('#exclusions-more').hidden = !list.next;
    if (list.error) { items.replaceChildren(h('li', { class: 'empty' }, list.error)); meta.hidden = true; return; }
    if (!list.loaded) { items.replaceChildren(skeleton('rows', 3)); meta.hidden = true; return; }
    meta.textContent = list.total ? `${count(list.total, 'exclusion', 'exclusions')}${list.next ? `, ${list.rows.length} shown` : ''}` : '';
    meta.hidden = !meta.textContent;
    if (!list.rows.length) {
      items.replaceChildren(h('li', { class: 'empty' }, 'Nothing is excluded. Exclude a film or a series from its page, a season or an episode from its series.'));
      return;
    }
    items.querySelector(':scope > .empty')?.remove();
    reconcile(items, list.rows, keyOf, createRow, updateRow);
  },
  leave() { list.loaded = false; list.rows = []; list.next = null; list.error = null; },
};
