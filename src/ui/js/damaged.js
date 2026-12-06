import { dateTime, episodeCode } from './format.js';
import { $, h, icon, reconcile } from './dom.js';
import { act, toast, skeleton } from './components.js';
import { link } from './link.js';
import { views, currentView, itemsOf } from './store.js';

// Damaged files: the library check that finds them, and their replacement.
// A check reads a few blocks of each file, one file at a time; nothing is
// ever changed by it. A replacement downloads a new copy and takes the old
// file's place only once the new one is complete and verified.

const state = { check: null, replacements: [], error: null, loading: false, loaded: false };
let timer = 0;

const count = (n, one, many) => `${n} ${n === 1 ? one : many}`;

const STATUS = {
  waiting: ['Waiting for its check', ''],
  checking: ['Being checked', ''],
  to_search: ['Damaged · a release is looked for next', 'warn'],
  searching: ['Looking for a release', ''],
  queued: ['A new copy is on its way', ''],
  replaced: ['Replaced', 'ok'],
  sound: ['Sound: kept as it is', 'ok'],
  no_release: ['No release fits', 'warn'],
  pending: ['Another new version is on its way', ''],
  excluded: ['Excluded: not replaced', ''],
  failed: ['Failed: the old file is kept', 'bad'],
  cancelled: ['Cancelled: the old file is kept', ''],
};

/** What an item names, for a question or a toast. */
function named(item) {
  if (item.job_id) return 'this file';
  if (item.kind === 'movie') return 'this film';
  if (item.kind === 'episode') return episodeCode(item);
  if (item.kind === 'season') return Number(item.season) ? `the damaged files of season ${item.season}` : 'the damaged files of the specials';
  return 'the damaged files of this series';
}

/** Asks for the replacement of `items` after the owner confirms. A season or
    a series replaces only the files its check finds damaged. */
export async function replaceFiles(items, what = named(items[0] ?? {})) {
  const question = `Replace ${what}? Mynou downloads a new copy and swaps it in only once it is complete and verified; until then the file stays as it is.`;
  if (!confirm(question)) return null;
  const reply = await link.call('POST', '/api/library/replace/control', { action: 'replace', items });
  const listed = itemsOf(reply.items).length;
  const skipped = itemsOf(reply.skipped).length;
  toast(`${count(listed, 'file', 'files')} to check and replace${skipped ? `, ${skipped} left out` : ''}. Follow them in Library → Damaged files`);
  state.loaded = false;
  if (currentView() === 'damaged') load();
  return reply;
}

/** A button that asks for a replacement. */
export function replaceButton(item, text, { compact = false, what } = {}) {
  const button = h('button', { type: 'button', class: compact ? 'icon-button' : 'secondary', title: text, 'aria-label': text },
    icon('retry'), compact ? null : h('span', {}, text));
  button.addEventListener('click', () => act(button, () => replaceFiles([item], what)));
  return button;
}

/** Starts a check of the whole library, or of one film or series. */
export async function startCheck(title = null) {
  const body = { action: 'start', ...(title ?? {}) };
  const reply = await link.call('POST', '/api/library/check/control', body);
  state.check = reply;
  toast(title ? 'Check started: follow it in Library → Damaged files' : 'Check started');
  if (currentView() === 'damaged') render();
  return reply;
}

/** Every damaged file the check found, page after page. */
async function allFindings(first) {
  const items = [...itemsOf(first.items)];
  let after = first.next;
  for (let pages = 0; after && pages < 50; pages += 1) {
    const page = await link.call('GET', `/api/library/check?limit=200&after=${encodeURIComponent(after)}`);
    items.push(...itemsOf(page.items));
    after = page.next;
  }
  return items;
}

async function allReplacements() {
  const items = [];
  let after = null;
  for (let pages = 0; pages < 20; pages += 1) {
    const page = await link.call('GET', `/api/library/replace?limit=200${after ? `&after=${after}` : ''}`);
    items.push(...itemsOf(page.items));
    after = page.next;
    if (!after) break;
  }
  return items;
}

async function load() {
  if (state.loading) return;
  state.loading = true;
  state.error = null;
  try {
    const check = await link.call('GET', '/api/library/check?limit=200');
    check.items = await allFindings(check);
    state.check = check;
    state.replacements = await allReplacements();
    state.loaded = true;
  } catch (error) {
    state.error = error.message;
  } finally {
    state.loading = false;
    if (currentView() === 'damaged') render();
  }
}

/** Reads again every few seconds while something moves. */
function schedule() {
  clearTimeout(timer);
  const busy = ['listing', 'running'].includes(state.check?.state)
    || state.replacements.some((r) => ['waiting', 'checking', 'to_search', 'searching', 'queued'].includes(r.status));
  if (busy && currentView() === 'damaged') timer = setTimeout(load, 3000);
}

/** Findings grouped by film or season, the order the check met them. */
function groups(findings) {
  const found = new Map();
  for (const finding of findings) {
    const media = finding.media;
    const key = media ? `${media.kind}:${media.tmdb_id}:${media.kind === 'episode' ? media.season : ''}` : `file:${finding.path}`;
    if (!found.has(key)) found.set(key, { key, media, files: [] });
    found.get(key).files.push(finding);
  }
  return [...found.values()];
}

function groupTitle(group) {
  const media = group.media;
  if (!media) return 'Files Mynou cannot name';
  if (media.kind === 'movie') return [media.title, Number(media.year) || null].filter(Boolean).join(' · ');
  return `${media.title} · ${Number(media.season) ? `Season ${media.season}` : 'Specials'}`;
}

/** The item that replaces a whole group: a season, or the one film. */
function groupItem(group) {
  const media = group.media;
  if (!media) return null;
  if (media.kind === 'episode') {
    return { kind: 'season', tmdb_id: media.tmdb_id, season: media.season, title: media.title, ...(Number(media.year) ? { year: media.year } : {}) };
  }
  return group.files[0]?.replace ?? null;
}

function findingRow() {
  return h('li', { class: 'row' },
    h('span', { class: 'row-state', dataset: { tone: 'bad' } }, icon('alert')),
    h('div', { class: 'open' }, h('span', { class: 'title' }), h('span', { class: 'sub' })),
    h('div', { class: 'buttons' }));
}

function updateFinding(el, finding) {
  const media = finding.media;
  $('.title', el).textContent = media?.kind === 'episode' ? `${episodeCode(media)} · ${finding.name}` : finding.name;
  $('.sub', el).textContent = finding.damage?.reason ?? '';
  el.title = finding.path;
  // A finding never changes: its button is made once.
  if (el._made) return;
  el._made = true;
  $('.buttons', el).replaceChildren(finding.replace
    ? replaceButton(finding.replace, `Replace ${finding.name}`, { compact: true, what: finding.name })
    : h('span', { class: 'badge', title: 'Name its title in the API to replace it' }, 'Unknown title'));
}

function renderFindings(findings) {
  const list = $('#damaged-findings');
  if (!findings.length) {
    list.replaceChildren(h('p', { class: 'empty' }, state.check?.run ? 'No damaged file found so far.' : 'No check has run since Mynou started.'));
    return;
  }
  list.querySelector(':scope > .empty')?.remove();
  reconcile(list, groups(findings), (g) => g.key, () => h('section', { class: 'damaged-group' },
    h('div', { class: 'section-heading' }, h('div', {}, h('h2'), h('p')), h('div', { class: 'group-actions' })),
    h('ol', { class: 'activity-list' })), (el, group) => {
    $('h2', el).textContent = groupTitle(group);
    $('p', el).textContent = count(group.files.length, 'damaged file', 'damaged files');
    const item = groupItem(group);
    const several = item && group.files.length > 1;
    if (el._several !== several) {
      el._several = several;
      $('.group-actions', el).replaceChildren(several
        ? replaceButton(item, 'Replace all', { what: `the damaged files of ${groupTitle(group)}` }) : '');
    }
    reconcile($('ol', el), group.files, (f) => f.id, findingRow, updateFinding);
  });
}

function replacementRow() {
  return h('li', { class: 'row' },
    h('span', { class: 'row-state' }),
    h('div', { class: 'open' }, h('span', { class: 'title' }), h('span', { class: 'sub' })),
    h('time', { class: 'row-time' }));
}

function updateReplacement(el, entry) {
  const [text, tone] = STATUS[entry.status] ?? [entry.status, ''];
  const mark = $('.row-state', el);
  mark.dataset.tone = tone;
  mark.replaceChildren(icon(tone === 'ok' ? 'check' : tone === 'bad' || tone === 'warn' ? 'alert' : 'clock'));
  $('.title', el).textContent = entry.kind === 'episode' ? `${entry.title} · ${episodeCode(entry)}` : entry.title || entry.name;
  $('.sub', el).textContent = [text, entry.release_title, entry.detail].filter(Boolean).join(' · ');
  $('.row-time', el).textContent = dateTime(entry.updated_at) ?? '';
  el.title = entry.path;
}

function render() {
  const check = state.check;
  const meta = $('#damaged-meta');
  const items = state.loaded ? itemsOf(check?.items) : [];
  if (state.error) {
    meta.textContent = state.error;
    meta.hidden = false;
  } else if (check?.run) {
    const files = Number(check.files) || 0;
    const done = Number(check.checked) || 0;
    const titles = Array.isArray(check.scopes) ? check.scopes.length : 0;
    const scope = check.scope ? 'One title' : titles > 1 ? `${titles} titles` : 'The whole library';
    const stateText = { listing: 'listing the files', running: `${done} of ${files} files checked`, cancelled: `cancelled after ${done} of ${files} files`,
      finished: `${files} files checked`, failed: `failed: ${check.error ?? ''}` }[check.state] ?? check.state;
    meta.textContent = [`${scope}: ${stateText}`, count(Number(check.damaged) || 0, 'damaged file', 'damaged files'),
      Number(check.unchecked) && `${check.unchecked} could not be read`, check.finished_at && `finished ${dateTime(check.finished_at)}`].filter(Boolean).join(' · ');
    meta.hidden = false;
  } else {
    meta.textContent = state.loaded ? 'No check has run since Mynou started.' : '';
    meta.hidden = !meta.textContent;
  }
  const running = ['listing', 'running'].includes(check?.state);
  $('#damaged-start').hidden = running;
  $('#damaged-cancel').hidden = !running;
  $('#damaged-resume').hidden = !check?.resumable;
  if (!state.loaded) {
    $('#damaged-findings').replaceChildren(skeleton('rows', 3));
  } else {
    renderFindings(items);
  }
  const list = $('#damaged-replacements');
  if (state.loaded && !state.replacements.length) list.replaceChildren(h('li', { class: 'empty' }, 'Nothing was asked to be replaced since Mynou started.'));
  else if (state.loaded) {
    list.querySelector(':scope > .empty')?.remove();
    reconcile(list, state.replacements.toReversed(), (r) => r.id, replacementRow, updateReplacement);
  }
  schedule();
}

views.damaged = {
  init() {
    $('#damaged-start').addEventListener('click', (event) => act(event.currentTarget, async () => {
      if (!confirm('Check every video file of the library? Mynou reads a few blocks of each file, one at a time, and changes nothing.')) return;
      await startCheck();
      await load();
    }));
    $('#damaged-cancel').addEventListener('click', (event) => act(event.currentTarget, async () => {
      state.check = await link.call('POST', '/api/library/check/control', { action: 'cancel' });
      await load();
    }, 'Check cancelled'));
    $('#damaged-resume').addEventListener('click', (event) => act(event.currentTarget, async () => {
      state.check = await link.call('POST', '/api/library/check/control', { action: 'resume' });
      await load();
    }, 'Check resumed'));
    $('#damaged-stop').addEventListener('click', (event) => act(event.currentTarget, async () => {
      if (!confirm('Cancel every replacement still on its way? The old files stay as they are.')) return;
      await link.call('POST', '/api/library/replace/control', { action: 'cancel' });
      await load();
    }, 'Replacements cancelled'));
  },
  render() {
    if (!state.loaded && !state.loading) load();
    render();
  },
  leave() { clearTimeout(timer); state.loaded = false; },
};
