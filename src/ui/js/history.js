import { TERMINAL_STATES, label, dateTime, episodeCode, qualityOf } from './format.js';
import { h, icon } from './dom.js';
import { quality, skeleton, toast } from './components.js';
import { link } from './link.js';
import { openJob } from './jobs.js';

// Where a title came from, as GET /api/activity/timeline tells it: each
// version of a film or an episode (the first one, its upgrades and its
// replacements) with who or what asked for it, the release and the indexer
// it came from, and its steps from the request to the library. A title page
// shows it in its "History" section and depends on nothing else here, so a
// richer history can take its place.

const ROLES = { original: 'First version', upgrade: 'Upgrade', replacement: 'Replacement' };
const ORIGINS = {
  manual: ['You', 'requests'],
  watchlist: ['Watchlist', 'list'],
  series: ['Followed series', 'series'],
  irc: ['IRC rule', 'network'],
  feed: ['Feed', 'sync'],
  upgrade: ['Upgrade', 'up'],
  replacement: ['Replacement', 'retry'],
  pack: ['Season pack', 'grid'],
  import: ['Import', 'down'],
};
const STEPS = {
  requested: ['Requested', 'requests'],
  adopted: ['Found in your library', 'library'],
  searched: ['Searched', 'search'],
  waiting: ['Waiting for its release', 'clock'],
  grabbed: ['Release chosen', 'check'],
  downloading: ['Download started', 'down'],
  downloaded: ['Downloaded', 'down'],
  imported: ['Added to your library', 'library'],
  available: ['Already in your library', 'library'],
  failed: ['Failed', 'alert'],
  retried: ['Tried again', 'retry'],
  cancelled: ['Cancelled', 'close'],
  excluded: ['Excluded', 'block'],
};
const VIA = { search: 'Found by a search', feed: 'Announced on a feed', irc: 'Announced on IRC', manual: 'Chosen by hand' };
const BAD = new Set(['failed', 'cancelled', 'excluded']);

const plural = (n, one, many = `${one}s`) => `${n} ${Number(n) === 1 ? one : many}`;

/** A requester account by name; the owner's own account is "you". */
const personOf = (requester) => (!requester ? null : requester.owner ? 'You' : requester.name || 'A requester');

/** Who or what asked for a version: a small label, dashed when it is a guess from an older record. */
function originChip(origin = {}, requester) {
  const [what, symbol] = ORIGINS[origin.kind] ?? ['Unknown', 'info'];
  const person = personOf(requester);
  const detail = [origin.name, person && person !== what ? `for ${person}` : null].filter(Boolean).join(' · ');
  const marks = { origin: origin.kind ?? '' };
  if (origin.derived) marks.derived = 'yes';
  return h('span', { class: 'origin', dataset: marks, title: origin.derived ? 'Read from an older record, so a best guess' : null },
    icon(symbol), h('span', {}, what), detail ? h('small', {}, detail) : null);
}

/** What a step says beyond its name. */
function stepWords(entry, step) {
  const found = step.found != null
    ? `${plural(step.found, 'release')} found${step.accepted != null ? `, ${step.accepted} acceptable` : ''}` : '';
  switch (step.step) {
    case 'requested': case 'adopted': {
      const person = personOf(entry.requester);
      return [person && person !== 'You' ? `For ${person}` : '', ''];
    }
    case 'searched': return [[Number(step.count) > 1 ? `${step.count} searches` : '', found, step.note].filter(Boolean).join(' · '), ''];
    case 'grabbed': return [[VIA[step.via], step.indexer && `on ${step.indexer}`, found].filter(Boolean).join(' · '), step.note ?? ''];
    case 'imported': return ['', step.note ?? ''];
    case 'retried': return [Number(step.count) > 1 ? `${step.count} times` : '', ''];
    default: return [step.note ?? '', ''];
  }
}

/** The steps of one version, oldest first. */
function steps(entry) {
  const list = Array.isArray(entry.steps) ? entry.steps : [];
  const open = !TERMINAL_STATES.has(entry.state);
  return h('ol', { class: 'sheet-timeline' }, list.map((step, i) => {
    const bad = BAD.has(step.step);
    const [name, symbol] = STEPS[step.step] ?? [label('job', step.step), 'info'];
    const [words, release] = stepWords(entry, step);
    const when = step.since ? `${dateTime(step.since)} – ${dateTime(step.at)}` : dateTime(step.at);
    return h('li', { class: bad ? 'is-bad' : open && i === list.length - 1 ? 'is-current' : 'is-done' },
      h('span', { class: 'timeline-mark' }, icon(bad ? 'alert' : symbol)),
      h('div', {}, h('strong', {}, name), words ? h('p', {}, words) : null, release ? h('p', { class: 'timeline-release' }, release) : null),
      h('time', { class: 'timeline-state' }, when));
  }));
}

/** Opens the sheet of a version, read again so it is whole. */
function details(id, button) {
  button.disabled = true;
  link.call('GET', `/api/jobs/${encodeURIComponent(id)}`).then((job) => openJob(job), (error) => toast(error.message, 'bad'))
    .finally(() => { button.disabled = false; });
}

/** One version: what it is, who asked, its release and its steps. */
function version(entry, { several, episodes }) {
  const request = entry.request ?? {};
  const release = entry.release ?? {};
  const traits = qualityOf(release.title).slice(0, 3);
  const open = h('button', { type: 'button', class: 'text-link history-open', 'aria-label': `Details of this ${ROLES[entry.role]?.toLowerCase() ?? 'version'}` }, 'Details');
  open.addEventListener('click', () => details(entry.id, open));
  const head = h('header', { class: 'story-head' },
    episodes && request.kind === 'episode' ? h('strong', {}, episodeCode(request)) : null,
    // The role, unless the origin already says it; episode by episode, only an upgrade or a replacement.
    (several && !episodes) || entry.role !== 'original' ? (entry.origin?.kind === entry.role ? null : h('strong', {}, ROLES[entry.role] ?? 'Version')) : null,
    traits.length ? quality(traits) : null,
    originChip(entry.origin, entry.requester),
    entry.story_derived ? h('small', { class: 'muted', title: 'This request predates recorded stories: its history tells what it can.' }, 'From its history') : null,
    open);
  const facts = [release.title, release.indexer && `from ${release.indexer}`].filter(Boolean).join(' · ');
  return h('section', { class: 'story-version history-version', dataset: { key: entry.id } },
    head,
    facts ? h('p', { class: 'history-release' }, facts) : null,
    entry.last_error && entry.state !== 'ready' ? h('p', { class: 'error' }, entry.last_error) : null,
    steps(entry));
}

/** The address of a timeline: a job (`{ job }`), or a film, an episode or a
    series by its TMDB identity (`{ kind, tmdb_id, season, episode }`). */
function query(subject = {}) {
  if (subject.job) return `job=${encodeURIComponent(subject.job)}`;
  const id = Number(subject.tmdb_id);
  if (!Number.isSafeInteger(id) || id < 1 || !['movie', 'series', 'episode'].includes(subject.kind)) return null;
  const params = new URLSearchParams({ kind: subject.kind, tmdb_id: String(id) });
  if (subject.kind === 'episode') {
    params.set('season', String(subject.season));
    params.set('episode', String(subject.episode));
  }
  return params.toString();
}

/** The history of a film, an episode or a series: an element filled once
    the service answers. With `episodes`, each version names its episode. */
export function titleHistory(subject, { episodes = false, empty = 'Nothing recorded yet.' } = {}) {
  const box = h('div', { class: 'story title-story' }, skeleton('lines', 3));
  const address = query(subject);
  if (!address) {
    box.replaceChildren(h('p', { class: 'muted history-empty' }, empty));
    return box;
  }
  link.call('GET', `/api/activity/timeline?${address}`).then((answer) => {
    const entries = Array.isArray(answer?.jobs) ? answer.jobs : [];
    if (!entries.length) { box.replaceChildren(h('p', { class: 'muted history-empty' }, empty)); return; }
    const several = entries.length > 1;
    box.replaceChildren(...entries.map((entry) => version(entry, { several, episodes })));
    if (answer.truncated) box.append(h('p', { class: 'muted' }, 'Only the latest versions are shown.'));
  }, (error) => box.replaceChildren(h('p', { class: 'error' }, error.message)));
  return box;
}
