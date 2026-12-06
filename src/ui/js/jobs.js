import { TERMINAL_STATES, label, jobLabel, notYetAvailable, availableOn, wantedNote, formatBytes, timeOf, relativeTime, dateTime, duration, JOB_ICONS, jobTone, toneOf, qualityOf, qualityFacts, episodeCode, mediaLabel, fractionOf } from './format.js';
import { $, h, icon } from './dom.js';
import { Motion, progressBar, setProgress, setWorking } from './motion.js';
import { quality, toast, openDetail, act, skeleton, sheetPoster, sheetTabs, sheetSection, sheetFacts, copyButton, catalogEntry, artFor } from './components.js';
import { link } from './link.js';
import { data, views, itemsOf, titleOf, transferOf, transferSizes, rateOf, jobsLoaded, currentView, currentParam } from './store.js';
import { openReleases, requestSearch } from './releases.js';
import { titleQuality } from './quality.js';
import { exclusionButton, titleExclusions } from './exclusions.js';
import { replaceButton } from './damaged.js';

// Activity: who asked for each film and episode, what holds back the ones
// that wait, what is on its way and what arrived. The service sorts every
// request into a list and a group (GET /api/activity); this page says why a
// request waits, what Mynou does next and what the operator can do about it.

// ------------------------------------------------------------- titles --
// The page of a title in the library: #library/movie/ID, #library/series/ID,
// and an episode on its series' page, #library/series/ID/s01e02.
// The library's shared helper of the same signature replaces this one once
// both are on trunk.
const pad = (n) => String(n).padStart(2, '0');
const TITLE_PAGES = { movie: 'movie', series: 'series', episode: 'series', season: 'series' };
function titleHref(kind, id, season, episode) {
  const page = TITLE_PAGES[kind];
  const key = String(id ?? '').trim();
  if (!page || !/^[1-9][0-9]{0,15}$/.test(key)) return null;
  const base = `#library/${page}/${key}`;
  const s = Number(season);
  const e = Number(episode);
  return page === 'series' && Number.isInteger(s) && s >= 0 && Number.isInteger(e) && e > 0 ? `${base}/s${pad(s)}e${pad(e)}` : base;
}
const requestHref = (request = {}) =>
  titleHref(request.kind, request.tmdb_id, request.kind === 'episode' ? request.season : undefined, request.episode);

// ------------------------------------------------------------ origins --
// Where a request came from: [label, icon].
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

/** A requester account by name; the owner's own account is "you". */
const personOf = (requester) => (!requester ? null : requester.owner ? 'You' : requester.name || 'A Plex account');

/** Who or what asked for a request: [what, detail]. */
function originWords(origin = {}, requester) {
  const person = personOf(requester);
  switch (origin.kind) {
    case 'manual': return ['You', 'by hand'];
    case 'watchlist': return person ? [person, 'watchlist'] : ['Watchlist', ''];
    case 'irc': return ['IRC rule', [origin.name ?? origin.detail, person && `for ${person}`].filter(Boolean).join(' · ')];
    case 'feed': return ['Feed', origin.name ?? ''];
    case 'replacement': return ['Replacement', 'damaged file'];
    default: return [ORIGINS[origin.kind]?.[0] ?? 'Unknown', person ? `for ${person}` : ''];
  }
}

/** The origin of a request as a small label; a guess from an older record says so. */
function originChip(origin = {}, requester) {
  const [what, detail] = originWords(origin, requester);
  const guessed = origin.derived ? 'Read from an older record, so a best guess' : null;
  return h('span', { class: 'origin', dataset: marks({ origin: origin.kind ?? '', derived: origin.derived ? 'yes' : undefined }), title: guessed },
    icon(ORIGINS[origin.kind]?.[1] ?? 'info'), h('span', {}, what), detail ? h('small', {}, detail) : null);
}

/** "Requested by Alice, from her watchlist": the first step of a story. */
function originSentence(origin = {}, requester) {
  const person = personOf(requester);
  const by = person === 'You' ? 'you' : person;
  switch (origin.kind) {
    case 'manual': return 'By you, by hand';
    case 'watchlist': return by ? `From the watchlist of ${by}` : 'From a watchlist';
    case 'series': return 'A new episode of a series you follow';
    case 'irc': return `By an IRC rule${origin.name ?? origin.detail ? ` on ${origin.name ?? origin.detail}` : ''}${by ? `, for ${by}` : ''}`;
    case 'feed': return `From a feed${origin.name ? ` of ${origin.name}` : ''}`;
    case 'upgrade': return 'To upgrade the file in your library';
    case 'replacement': return 'To replace a damaged file';
    case 'pack': return 'With the season pack of its series';
    case 'import': return 'Imported from files already on disk';
    default: return '';
  }
}

// ------------------------------------------------------------- groups --
// Each group of the lists: its title, its tone and what happens next.
const GROUPS = {
  import_failed: ['Import failed', 'bad', 'Downloaded, but it could not be added to your library. Retry the import, or choose another release.'],
  download_failed: ['Download failed', 'bad', 'The transfer stopped before the end. Search again, or choose another release.'],
  grab_failed: ['Refused by the indexer', 'bad', 'The indexer or tracker would not hand the release over. Search again for another one, or choose one by hand.'],
  failed: ['Failed', 'bad', 'Mynou stopped trying. Retry, choose a release by hand, or give up.'],
  unreachable: ['Indexers unreachable', 'bad', 'The last search reached no indexer. Mynou tries again by itself; check the indexers if it lasts.'],
  all_refused: ['Every release refused', 'warn', 'Releases exist, but none fits the quality profile. Choose one by hand, or loosen the profile.'],
  no_release: ['No release yet', 'warn', 'No indexer offers one. Mynou searches again by itself and takes at once a release a feed or IRC announces.'],
  disk: ['Waiting for disk space', 'warn', 'The download waits until there is room. Free some space and it goes on by itself.'],
  retrying: ['Trying again soon', 'warn', 'It failed; Mynou tries again by itself.'],
  not_released: ['Not out yet', '', 'Mynou starts looking for these on their release day.'],
  upgrade_failed: ['Upgrade failed', 'bad', 'The better release could not be fetched. The current file stays in your library.'],
  downloading: ['Downloading', 'accent', ''],
  importing: ['Adding to the library', 'accent', ''],
  processing: ['Looking for a release', 'accent', ''],
  queued: ['Waiting their turn', '', ''],
  scanning: ['Checking the files', 'accent', ''],
  staged: ['Staged', '', ''],
  imported: ['Arrived', 'ok', ''],
  available: ['Already in your library', 'ok', ''],
  cancelled: ['Cancelled', '', ''],
};

const TABS = [
  ['attention', 'Needs attention'],
  ['progress', 'In progress'],
  ['arrived', 'Arrived'],
  ['all', 'History'],
];
const EMPTY = {
  attention: 'Nothing waits on you: every request is on its way or in your library.',
  progress: 'Nothing is on its way right now.',
  arrived: 'Nothing arrived in the last 30 days.',
  all: 'No request yet.',
};
// The time each list sorts and dates its rows by.
const ROW_TIME = { attention: 'updated_at', progress: 'updated_at', arrived: 'arrived_at', all: 'created_at' };
const PERIODS = { day: 86_400, week: 7 * 86_400, month: 30 * 86_400, quarter: 90 * 86_400 };
const PAGE = 100;

/** Data attributes without the unset ones, which would read "undefined". */
const marks = (values) => Object.fromEntries(Object.entries(values).filter(([, value]) => value !== undefined && value !== null));
const count = (n, one, many) => `${n} ${Number(n) === 1 ? one : many}`;
const kindOf = (item) => item.request?.kind;

/** What the last automatic search found, in a few words. */
function searchWords(search) {
  if (!search) return '';
  const found = Number(search.found) || 0;
  const accepted = Number(search.accepted) || 0;
  const asked = Number(search.indexers) || 0;
  const answered = Number(search.answered) || 0;
  const reach = asked && answered < asked ? ` from ${answered} of ${asked} indexers` : '';
  if (!found) return `nothing found${reach}`;
  return `${count(found, 'release', 'releases')} found${reach}, ${accepted ? `${accepted} fit` : 'none fits'}`;
}

/** When Mynou searches again, in a few words. */
const nextSearch = (item) =>
  (timeOf(item.next_attempt_at) > Date.now() ? `next search ${relativeTime(item.next_attempt_at)}` : 'next search soon');

/** Why a request is where it is, or how far it got: [text, tone]. */
function reasonOf(item) {
  const error = item.last_error ?? '';
  const searched = timeOf(item.searched_at) ? `searched ${relativeTime(item.searched_at)}` : '';
  switch (item.group) {
    case 'not_released': return [`Out ${availableOn(item)}`, ''];
    case 'no_release': return [[searchWords(item.search) || searched, nextSearch(item)].filter(Boolean).join(' · '), ''];
    case 'all_refused': {
      const [top] = itemsOf(item.search?.refusals);
      return [[searchWords(item.search), top && `mostly: ${top.reason}`].filter(Boolean).join(' · '), 'warn'];
    }
    case 'unreachable': return [[error, nextSearch(item)].filter(Boolean).join(' · '), 'bad'];
    case 'retrying': return [[error, `tried again ${relativeTime(item.next_attempt_at)}`, Number(item.attempts) > 1 && `attempt ${item.attempts}`].filter(Boolean).join(' · '), 'bad'];
    case 'import_failed': case 'download_failed': case 'grab_failed': case 'failed': case 'upgrade_failed':
      return [error || 'Stopped with no reason recorded', 'bad'];
    case 'disk': return [error, 'warn'];
    case 'downloading': return [downloadWords(item), ''];
    case 'processing': return [error || [searchWords(item.search), searched].filter(Boolean).join(' · '), error ? 'warn' : ''];
    default: return [error, error ? 'warn' : ''];
  }
}

/** Progress of a download: the live transfer when it is on the page, else the last recorded fraction. */
function downloadWords(item) {
  const live = jobsLoaded().find((job) => job.id === item.id);
  const fraction = fractionOf(live?.progress ?? item.progress);
  const transfer = transferOf(item);
  const { done, total } = transferSizes(transfer);
  const rate = rateOf(transfer);
  return [`${Math.round(fraction * 100)}%`, total && `${formatBytes(Math.min(done, total))} of ${formatBytes(total)}`,
    rate && `${formatBytes(rate)}/s`, rate && total > done && `${duration((total - done) / rate)} left`].filter(Boolean).join(' · ');
}
const progressOf = (item) => fractionOf(jobsLoaded().find((job) => job.id === item.id)?.progress ?? item.progress);

/** The release of a request: its quality, size, indexer and profile, and for an upgrade what it replaces. */
function releaseLine(item, view) {
  const release = item.release;
  if (!release) return null;
  const traits = qualityOf(release.title);
  const before = item.previous ? qualityOf(item.previous.title) : [];
  const facts = [
    Number(release.size_bytes) ? formatBytes(release.size_bytes) : null,
    // A release a feed announced names its indexer once, in its origin.
    release.indexer && !(item.origin?.kind === 'feed' && item.origin.name === release.indexer) ? release.indexer : null,
    view === 'progress' ? release.profile : null,
    view === 'progress' && Number(item.search?.accepted) > 1 ? `best of ${item.search.accepted} that fit` : null,
  ].filter(Boolean);
  return h('span', { class: 'activity-release', title: release.title },
    before.length && traits.length ? h('span', { class: 'activity-upgrade' }, quality(before), icon('next'), quality(traits))
      : traits.length ? quality(traits) : null,
    facts.length ? h('span', {}, facts.join(' · ')) : null);
}

// ------------------------------------------------------------ actions --
/** A small button of a row. */
const rowButton = (text, iconName, run, { primary = false, danger = false } = {}) => {
  const button = h('button', { type: 'button', class: `${primary ? 'secondary small' : 'icon-button'}${danger ? ' danger' : ''}`, title: text, 'aria-label': text },
    icon(iconName), primary ? h('span', {}, text) : null);
  button.addEventListener('click', () => run(button));
  return button;
};

/** A row whose request was just acted on fades until the lists are read again. */
function settled(button) {
  button.closest('.activity-row')?.classList.add('settled');
  soon();
}

/** The full record of a job, for its sheet and the release picker. */
const fullJob = (id) => link.call('GET', `/api/jobs/${encodeURIComponent(id)}`);

/** Whether the operator may pick a release for this request by hand. */
const searchable = (job) => ['movie', 'episode'].includes(job.request?.kind) && !job.request?.source_url && !job.request?.source_path
  && !job.pack_file && !itemsOf(job.imports).length && job.state !== 'ready';

/** What can be done from a row: search now, pick a release, give up, exclude, and see its story. */
function rowActions(item) {
  const request = item.request ?? {};
  const name = mediaLabel(request);
  const wanted = item.state === 'wanted';
  const buttons = [];
  if (wanted || item.state === 'failed' || item.state === 'cancelled') {
    const verb = wanted ? (notYetAvailable(item) ? 'Check again' : 'Search now') : 'Retry';
    buttons.push(rowButton(verb, wanted ? 'search' : 'retry', (button) => act(button, async () => {
      await link.call('POST', `/api/jobs/${encodeURIComponent(item.id)}/retry`, {});
      settled(button);
    }, wanted ? 'Search queued' : 'Retry queued'), { primary: item.view === 'attention' }));
  }
  if ((wanted || item.state === 'failed') && item.group !== 'not_released' && ['movie', 'episode'].includes(request.kind) && !item.internal) {
    buttons.push(rowButton('Choose a release', 'list', (button) => act(button, async () => {
      const job = await fullJob(item.id);
      if (!searchable(job)) throw new Error('This request takes no release chosen by hand');
      openReleases(mediaLabel(job.request), requestSearch(job.request), { label: name, run: () => openJob(job, undefined, 'acquisition') });
    })));
  }
  if (!TERMINAL_STATES.has(item.state)) {
    buttons.push(rowButton('Give up', 'close', (button) => act(button, async () => {
      await link.call('POST', `/api/jobs/${encodeURIComponent(item.id)}/cancel`, {});
      settled(button);
    }, 'Cancelled'), { danger: true }));
  }
  // A title that waits can be excluded: Mynou then never fetches it again, whoever asks.
  if (item.view === 'attention' && request.tmdb_id != null && ['movie', 'episode'].includes(request.kind) && !item.upgrade_parent) {
    const scope = request.kind === 'movie' ? { kind: 'movie', tmdb_id: request.tmdb_id, title: request.title, year: request.year }
      : { kind: 'episode', tmdb_id: request.tmdb_id, season: request.season, episode: request.episode, title: request.title, year: request.year };
    const exclude = exclusionButton(scope, new Map(), () => settled(exclude), { compact: true });
    buttons.push(exclude);
  }
  const story = rowButton('Its story', 'info', () => openItem(item));
  story.dataset.act = 'story';
  buttons.push(story);
  return h('div', { class: 'buttons activity-actions' }, buttons);
}

/** Opens the sheet of a request at its story. */
async function openItem(item) {
  try { openJob(await fullJob(item.id), undefined, 'acquisition'); } catch (error) { toast(error.message, 'bad'); }
}

// --------------------------------------------------------------- rows --
function activityRow(item, view) {
  const request = item.request ?? {};
  const href = requestHref(request);
  const name = request.title || titleOf(item);
  const tone = item.view === 'attention' ? GROUPS[item.group]?.[1] || 'warn' : jobTone(item.state);
  const [reason, reasonTone] = reasonOf(item);
  const code = kindOf(item) === 'episode' ? episodeCode(request) : Number(request.year) ? String(request.year) : '';
  const at = item[ROW_TIME[view]] ?? item.updated_at;
  const stamp = timeOf(at);
  const bar = ['downloading', 'importing', 'processing'].includes(item.state) ? progressBar('Progress') : null;
  if (bar && item.state === 'downloading') setProgress(bar, `activity:${item.id}`, progressOf(item));
  else if (bar) setWorking(bar);
  const row = h('li', { class: 'row activity-row', dataset: { key: item.id, group: item.group } },
    h('span', { class: 'row-state', dataset: { tone } }, icon(item.state === 'wanted' ? 'clock' : JOB_ICONS[item.state] ?? 'clock')),
    h('div', { class: 'activity-main' },
      h('div', { class: 'activity-head' },
        href ? h('a', { class: 'title', href, title: `Open the page of ${name}` }, name) : h('span', { class: 'title' }, name),
        code ? h('span', { class: 'activity-code' }, code) : null,
        view === 'all' ? h('span', { class: 'badge', dataset: { tone: jobTone(item.state) } }, jobLabel(item)) : null),
      reason ? h('p', { class: 'sub', dataset: { tone: reasonTone }, title: reason }, reason) : null,
      h('div', { class: 'activity-meta' }, originChip(item.origin, item.requester), releaseLine(item, view))),
    h('time', { class: 'row-time', dateTime: Number.isNaN(stamp) ? undefined : new Date(stamp).toISOString(), title: dateTime(at) }, relativeTime(at)),
    rowActions(item),
    bar);
  // The row opens the request's story; its links and buttons do what they say.
  row.addEventListener('click', (event) => { if (!event.target.closest('a, button')) openItem(item); });
  return row;
}

/** The latest progress of the downloads on screen, between two reads of the lists. */
function refreshProgress() {
  for (const row of document.querySelectorAll('#jobs-items .activity-row[data-group="downloading"]')) {
    const item = activity.items.find((i) => i.id === row.dataset.key);
    if (!item) continue;
    const bar = $('.progress', row);
    if (bar) setProgress(bar, `activity:${item.id}`, progressOf(item));
    const sub = $('.sub', row);
    const words = downloadWords(item);
    if (sub && sub.textContent !== words) sub.textContent = words;
  }
}

// ----------------------------------------------------------- sections --
const dayFormat = new Intl.DateTimeFormat(undefined, { weekday: 'long', day: 'numeric', month: 'long' });
/** "Today", "Yesterday" or the date of a day. */
function dayName(ms) {
  const day = new Date(ms);
  day.setHours(0, 0, 0, 0);
  const today = new Date();
  today.setHours(0, 0, 0, 0);
  const days = Math.round((today - day) / 86_400_000);
  return days === 0 ? 'Today' : days === 1 ? 'Yesterday' : dayFormat.format(day);
}

/** The most frequent refusals of a group's requests, summed. */
function topRefusals(items) {
  const found = new Map();
  for (const item of items) {
    for (const refusal of itemsOf(item.search?.refusals)) found.set(refusal.reason, (found.get(refusal.reason) ?? 0) + (Number(refusal.count) || 0));
  }
  return [...found].sort((a, b) => b[1] - a[1]).slice(0, 3);
}

/** A group of rows under a heading that says what holds them and what comes next. */
function groupSection(group, items, view, total) {
  const [title, tone, next] = GROUPS[group] ?? [label('job', group), '', ''];
  const refusals = group === 'all_refused' ? topRefusals(items) : [];
  return h('section', { class: 'activity-group', dataset: { group } },
    h('header', { class: 'activity-group-head' },
      h('h2', {}, h('span', { class: 'activity-dot', dataset: { tone } }), title, h('span', { class: 'activity-count' }, String(total ?? items.length))),
      next ? h('p', {}, next) : null,
      refusals.length ? h('ul', { class: 'activity-reasons', 'aria-label': 'Why the releases were refused' },
        refusals.map(([reason, n]) => h('li', {}, h('span', {}, reason), h('b', {}, count(n, 'release', 'releases'))))) : null),
    h('ol', { class: 'activity-list' }, items.map((item) => activityRow(item, view))));
}

function sections(items, view, groups) {
  if (view === 'all') return [h('ol', { class: 'activity-list' }, items.map((item) => activityRow(item, view)))];
  if (view === 'arrived') {
    const days = new Map();
    for (const item of items) {
      const at = timeOf(item.arrived_at ?? item.updated_at);
      const key = Number.isNaN(at) ? '' : dayName(at);
      if (!days.has(key)) days.set(key, []);
      days.get(key).push(item);
    }
    return [...days].map(([day, rows]) => h('section', { class: 'activity-group' },
      h('header', { class: 'activity-group-head' }, h('h2', {}, day || 'Some time ago', h('span', { class: 'activity-count' }, String(rows.length)))),
      h('ol', { class: 'activity-list' }, rows.map((item) => activityRow(item, view)))));
  }
  // The service sends the rows sorted by group; each group heads its own rows.
  const order = [];
  const byGroup = new Map();
  for (const item of items) {
    if (!byGroup.has(item.group)) { byGroup.set(item.group, []); order.push(item.group); }
    byGroup.get(item.group).push(item);
  }
  const totals = new Map(itemsOf(groups).map((g) => [g.group, Number(g.count) || 0]));
  return order.map((group) => groupSection(group, byGroup.get(group), view, totals.get(group)));
}

// -------------------------------------------------------------- state --
const filters = { origin: '', requester: '', kind: '', period: '', state: '', q: '', internal: false };
const activity = {
  key: '', answer: null, items: [], error: null, loading: false, more: false,
  generation: 0, version: 0, shown: -1, controls: '', at: 0, stale: false, timer: 0,
};
const viewOf = () => (TABS.some(([id]) => id === currentParam()) ? currentParam() : 'attention');
const keyOf = () => JSON.stringify([viewOf(), filters]);

/** A query value; an account ID keeps the characters the service checks it with. */
const queryValue = (value) => encodeURIComponent(value).replace(/%3A/gi, ':').replace(/%40/g, '@');
function activityQuery(view, offset, limit) {
  const params = { view, limit };
  if (offset) params.offset = offset;
  if (filters.origin) params.origin = filters.origin;
  if (filters.requester) params.requester = filters.requester;
  if (filters.kind) params.kind = filters.kind;
  if (view === 'all' && filters.state) params.state = filters.state;
  if (PERIODS[filters.period]) params.since = Math.floor(Date.now() / 1000) - PERIODS[filters.period];
  if (filters.q) params.q = filters.q;
  if (filters.internal) params.internal = 1;
  return Object.entries(params).map(([name, value]) => `${name}=${queryValue(String(value))}`).join('&');
}

/** Reads the list on screen again, or its next page. Only the latest read is shown. */
async function loadActivity(more = false) {
  const view = viewOf();
  const key = keyOf();
  if (more && (!activity.answer?.next || activity.loading || activity.answer.key !== key)) return;
  const generation = ++activity.generation;
  clearTimeout(activity.timer);
  Object.assign(activity, { timer: 0, stale: false, loading: true, more, key });
  views.jobs.render();
  try {
    // A refresh reads again as many rows as are shown, within one page of the service.
    const offset = more ? activity.items.length : 0;
    const limit = more ? PAGE : Math.min(500, Math.max(PAGE, activity.answer?.key === key ? activity.items.length : 0));
    const answer = await link.call('GET', `/api/activity?${activityQuery(view, offset, limit)}`);
    if (generation !== activity.generation) return;
    answer.key = key;
    const items = Array.isArray(answer.items) ? answer.items : [];
    Object.assign(activity, { answer, items: more ? [...activity.items, ...items] : items, error: null });
    activity.version += 1;
  } catch (error) {
    if (generation !== activity.generation) return;
    activity.error = error.message;
    if (more) toast(error.message, 'bad');
  } finally {
    if (generation === activity.generation) {
      // A read that failed waits like one that succeeded before the next.
      Object.assign(activity, { loading: false, at: Date.now() });
      if (currentView() === 'jobs') views.jobs.render();
    }
  }
}

/** Reads the lists again a moment after a change made from this page. */
function soon() {
  activity.stale = true;
  schedule(1500);
}

/** Reads the lists again once the service may have new ones: it keeps its
    digest for ten seconds, so a refresh waits at least that long after the last. */
function schedule(delay) {
  if (activity.timer || currentView() !== 'jobs') return;
  const wait = Math.max(delay, activity.at + 10_500 - Date.now());
  activity.timer = setTimeout(() => { activity.timer = 0; if (currentView() === 'jobs') loadActivity(); }, wait);
}

/** The jobs changed: the lists on screen are read again soon, the others when shown. */
export function refreshJobSearch() {
  activity.stale = true;
  schedule(1000);
}

// ----------------------------------------------------------- controls --
function tabButtons(answer) {
  const view = viewOf();
  const counts = answer?.counts ?? {};
  return TABS.map(([id, text]) => {
    const n = Number(counts[id]);
    return h('button', { type: 'button', 'aria-pressed': String(id === view), dataset: { view: id } },
      text, id !== 'all' && Number.isFinite(n) ? h('span', { dataset: marks({ tone: id === 'attention' && n ? 'warn' : undefined }) }, String(n)) : null);
  });
}

function originChips(answer) {
  const found = itemsOf(answer?.origins);
  if (!found.length && !filters.origin) return [];
  const total = found.reduce((sum, o) => sum + (Number(o.count) || 0), 0);
  const chip = (origin, text, n, iconName) => h('button', { type: 'button', 'aria-pressed': String(filters.origin === origin), dataset: { origin } },
    iconName ? icon(iconName) : null, text, h('span', {}, String(n)));
  return [chip('', 'Everyone', total, null), ...found.map((o) => chip(o.origin, ORIGINS[o.origin]?.[0] ?? o.origin, o.count, ORIGINS[o.origin]?.[1]))];
}

/** Each requester with what became of the titles they asked for. */
function peopleCards(answer) {
  const you = answer?.you;
  const people = [
    ...(Number(you?.requested) ? [{ ...you, you: true }] : []),
    ...itemsOf(answer?.requesters),
  ];
  if (!people.length) return [];
  return people.map((person) => {
    const name = person.you ? 'You, by hand' : person.owner ? 'Your watchlist' : personOf(person);
    const on = person.you ? filters.origin === 'manual' : filters.requester === person.id;
    const total = Number(person.requested) || 0;
    const parts = [['ready', 'ok'], ['pending', 'accent'], ['failed', 'bad'], ['cancelled', '']];
    return h('button', { type: 'button', class: 'person', 'aria-pressed': String(on), dataset: marks({ requester: person.you ? '' : person.id, you: person.you ? 'yes' : undefined }),
      title: on ? 'Show everyone' : `Show only what ${person.you ? 'you asked for by hand' : `${name} asked for`}` },
    h('span', { class: 'person-name' }, name),
    h('span', { class: 'person-figures' }, [count(total, 'title', 'titles'), Number(person.ready) && `${person.ready} ready`,
      Number(person.pending) && `${person.pending} waiting`, Number(person.failed) && `${person.failed} failed`].filter(Boolean).join(' · ')),
    h('span', { class: 'person-bar', 'aria-hidden': 'true' }, parts.map(([part, tone]) => (Number(person[part])
      ? h('i', { dataset: { tone }, style: `flex-grow: ${Number(person[part])}` }) : null))));
  });
}

function renderControls(answer) {
  const view = viewOf();
  // Rebuilt only when they change, so a control keeps its focus between pushes.
  const state = `${activity.version}:${keyOf()}`;
  if (activity.controls === state) return;
  activity.controls = state;
  const tabs = $('#activity-tabs');
  tabs.replaceChildren(...tabButtons(answer));
  const origins = $('#activity-origins');
  origins.replaceChildren(...originChips(answer));
  origins.hidden = !origins.childElementCount;
  const people = $('#activity-people');
  people.replaceChildren(...peopleCards(answer));
  people.hidden = !people.childElementCount;
  $('#job-state').hidden = view !== 'all';
  const meta = $('#activity-meta');
  const total = Number(answer?.total) || 0;
  meta.textContent = answer ? [answer.partial ? 'Only the latest requests were read' : null,
    view === 'all' && total ? count(total, 'request', 'requests') : null].filter(Boolean).join(' · ') : '';
}

// ----------------------------------------------------------- the view --
views.jobs = {
  init() {
    $('#activity-tabs').addEventListener('click', (event) => {
      const button = event.target.closest('button[data-view]');
      if (button) location.hash = button.dataset.view === 'attention' ? '#jobs' : `#jobs/${button.dataset.view}`;
    });
    $('#activity-origins').addEventListener('click', (event) => {
      const button = event.target.closest('button[data-origin]');
      if (!button) return;
      filters.origin = button.dataset.origin;
      loadActivity();
    });
    $('#activity-people').addEventListener('click', (event) => {
      const button = event.target.closest('button.person');
      if (!button) return;
      const on = button.getAttribute('aria-pressed') === 'true';
      if (button.dataset.you) {
        filters.requester = '';
        filters.origin = on ? '' : 'manual';
      } else {
        filters.requester = on ? '' : button.dataset.requester;
        if (filters.origin === 'manual') filters.origin = '';
      }
      loadActivity();
    });
    let typing = 0;
    $('#job-filter').addEventListener('input', (event) => {
      clearTimeout(typing);
      typing = setTimeout(() => { filters.q = event.target.value.trim().slice(0, 128); loadActivity(); }, 250);
    });
    const choose = (id, field) => $(id).addEventListener('change', (event) => { filters[field] = event.target.value; loadActivity(); });
    choose('#activity-kind', 'kind');
    choose('#activity-period', 'period');
    const states = $('#job-state');
    states.append(...['wanted', 'queued', 'processing', 'downloading', 'importing', 'ready', 'failed', 'cancelled']
      .map((state) => h('option', { value: state }, label('job', state))));
    choose('#job-state', 'state');
    $('#activity-internal').addEventListener('change', (event) => { filters.internal = event.target.checked; loadActivity(); });
    $('#jobs-more').addEventListener('click', (event) => act(event.currentTarget, () => loadActivity(true)));
  },
  render() {
    // A new list, new filters, or lists read long ago are read again; a
    // refresh keeps the rows on screen until the answer lands.
    const key = keyOf();
    if (!activity.loading && (activity.key !== key || (activity.stale && !activity.timer) || Date.now() - activity.at > 60_000)) {
      loadActivity();
      return;
    }
    const answer = activity.answer?.key === key ? activity.answer : null;
    // While another list is read, the figures of the last one stay.
    renderControls(activity.answer);
    $('#job-filter').parentElement.classList.toggle('busy', activity.loading && !activity.more && Boolean(filters.q));
    const list = $('#jobs-items');
    const more = $('#jobs-more');
    if (!answer) {
      more.hidden = true;
      if (activity.error && !activity.loading) list.replaceChildren(h('p', { class: 'empty' }, activity.error));
      else if (!list.querySelector('.loading')) list.replaceChildren(h('ol', { class: 'activity-list' }, skeleton('rows', 5)));
      activity.shown = -1;
      return;
    }
    more.hidden = !answer.next;
    more.textContent = `Show more (${activity.items.length} of ${answer.total})`;
    if (activity.shown === activity.version) { refreshProgress(); return; }
    activity.shown = activity.version;
    const view = viewOf();
    const filtered = filters.origin || filters.requester || filters.kind || filters.period || filters.q || (view === 'all' && filters.state);
    if (!activity.items.length) {
      list.replaceChildren(h('p', { class: 'empty' }, filtered ? 'Nothing matches these filters.' : EMPTY[view]));
      return;
    }
    const before = Motion.beforeLayout(list);
    list.replaceChildren(...sections(activity.items, view, answer.groups));
    Motion.afterLayout(list, before);
  },
  leave() {
    clearTimeout(activity.timer);
    activity.timer = 0;
  },
  /** Another list of the page enters under the tabs, which stay. */
  page: () => $('#jobs-items'),
};

// -------------------------------------------------------------- sheet --
/** What a library entry is now: [text, tone]; no text when all is well. */
export function libraryState(item) {
  if (item.imports_present === false) return ['File missing', 'bad'];
  if (item.pending_upgrade_id) return ['Upgrade on its way', 'accent'];
  if (item.baseline_required || item.group_baseline_required) return ['Release not recorded', 'warn'];
  return ['', 'ok'];
}

/** A job's state as its sheet tells it: [text, tone]. */
function jobStatus(job) {
  if (job.state === 'ready') {
    const [text, tone] = libraryState(job);
    return [text || 'In your library', tone];
  }
  return [jobLabel(job), job.state === 'failed' ? 'bad' : jobTone(job.state)];
}

/** What the retry action does: a wanted title is searched now, or its release date read again. */
function retryVerb(job) {
  if (job.state !== 'wanted') return 'Retry';
  return notYetAvailable(job) ? 'Check again' : 'Search now';
}

/** Why a wanted title waits, in a sentence. */
function wantedStatus(job) {
  if (notYetAvailable(job)) return `Not out yet. Mynou starts looking for it on ${availableOn(job)}.`;
  return `No acceptable release yet: it is ${wantedNote(job)}, and a release your feeds or IRC announce is taken at once.`;
}

// The steps of a story: [title, icon].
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
const FOUND_VIA = { search: 'Found by a search', feed: 'Announced on a feed', irc: 'Announced on IRC', manual: 'Chosen by you' };
const ROLES = { original: 'First version', upgrade: 'Upgrade', replacement: 'Replacement' };
const BAD_STEPS = new Set(['failed', 'cancelled', 'excluded']);

/** What one step says beyond its title. */
function stepWords(entry, step) {
  const found = step.found != null ? searchWords({ found: step.found, accepted: step.accepted }) : '';
  switch (step.step) {
    case 'requested': case 'adopted': return [originSentence(entry.origin, entry.requester)];
    case 'searched': return [[Number(step.count) > 1 ? `${step.count} searches` : '', found, step.note].filter(Boolean).join(' · ')];
    case 'grabbed': return [[FOUND_VIA[step.via], step.indexer && `on ${step.indexer}`, found].filter(Boolean).join(' · '), step.note];
    case 'imported': return ['', step.note];
    case 'retried': return [Number(step.count) > 1 ? `${step.count} times` : ''];
    default: return [step.note ?? ''];
  }
}

/** The steps of one request, oldest first. */
function storyList(entry) {
  const steps = itemsOf(entry.steps);
  const last = steps.length - 1;
  const open = !TERMINAL_STATES.has(entry.state);
  return h('ol', { class: 'sheet-timeline' }, steps.map((step, i) => {
    const current = i === last && open;
    const bad = BAD_STEPS.has(step.step);
    const [title, iconName] = STEPS[step.step] ?? [label('job', step.step), 'info'];
    const [words, release] = stepWords(entry, step);
    const when = step.since ? `${dateTime(step.since)} – ${dateTime(step.at)}` : dateTime(step.at);
    return h('li', { class: bad ? 'is-bad' : current ? 'is-current' : 'is-done' },
      h('span', { class: 'timeline-mark' }, icon(bad ? 'alert' : iconName)),
      h('div', {}, h('strong', {}, title), words ? h('p', {}, words) : null, release ? h('p', { class: 'timeline-release' }, release) : null),
      h('time', { class: 'timeline-state' }, when));
  }));
}

/** The story of a film or an episode: each version, from the request to the library. */
function storyOf(job) {
  const box = h('div', { class: 'story' }, skeleton('lines', 3));
  link.call('GET', `/api/activity/timeline?job=${encodeURIComponent(job.id)}`).then((answer) => {
    const entries = Array.isArray(answer?.jobs) ? answer.jobs : [];
    if (!entries.length) { box.replaceChildren(h('p', { class: 'muted' }, 'No story recorded.')); return; }
    const versions = entries.length > 1;
    box.replaceChildren(...entries.map((entry) => {
      const traits = qualityOf(entry.release?.title);
      const head = h('header', { class: 'story-head' },
        versions ? h('strong', {}, ROLES[entry.role] ?? 'Version') : null,
        traits.length ? quality(traits) : null,
        entry.id === job.id && versions ? h('span', { class: 'badge', dataset: { tone: 'accent' } }, 'This one') : null,
        originChip(entry.origin, entry.requester),
        entry.story_derived ? h('small', { class: 'muted', title: 'This request predates recorded stories: its history tells what it can.' }, 'From its history') : null);
      return h('section', { class: 'story-version', dataset: marks({ current: entry.id === job.id ? 'yes' : undefined }) }, head, storyList(entry));
    }));
    if (answer.truncated) box.append(h('p', { class: 'muted' }, 'Only the latest versions are shown.'));
  }, (error) => box.replaceChildren(h('p', { class: 'error' }, error.message)));
  return box;
}

/** What the last automatic search found and why it refused the rest. */
function lastSearch(job) {
  const search = job.search;
  if (!search) return null;
  const refusals = itemsOf(search.refusals);
  return sheetSection('Last search',
    h('p', { class: 'muted' }, `${searchWords(search).replace(/^./, (c) => c.toUpperCase())} · ${dateTime(search.at)}`),
    refusals.length ? h('ul', { class: 'activity-reasons' }, refusals.map((r) => h('li', {}, h('span', {}, r.reason), h('b', {}, count(r.count, 'release', 'releases'))))) : null);
}

/** The sheet of one film or episode: what it is, its files and how Mynou got it.
    `back` returns to the sheet it came from, such as its series; `first` is the tab it opens on. */
export async function openJob(job, back, first) {
  const request = job.request ?? {};
  const title = request.title ?? titleOf(job);
  const tone = toneOf(title);
  const episode = request.kind === 'episode';
  const ready = job.state === 'ready';
  const traits = qualityOf(job.release?.title);
  const [statusText, statusTone] = jobStatus(job);
  const transfer = transferOf(job);
  const { done, total } = transferSizes(transfer);
  const rate = rateOf(transfer);
  const kind = label('kind', request.kind);
  const entry = catalogEntry(request);

  // A film or an episode Mynou searches for itself can also take a release chosen by hand.
  const pickable = searchable(job);
  const retry = ['failed', 'cancelled', 'wanted'].includes(job.state);
  const again = { label: episode ? mediaLabel(request) : title, run: () => openJob(job, back) };
  const tabs = sheetTabs([
    ['overview', 'Overview', overviewTab(job, request, entry)],
    ['files', 'Files & quality', filesTab(job)],
    ['acquisition', 'Story', acquisitionTab(job, request)],
  ], first);
  const page = requestHref(request);
  const actions = h('div', { class: 'sheet-actions' },
    pickable ? h('button', { type: 'button', class: 'primary', onclick: () => openReleases(mediaLabel(request), requestSearch(request), again) },
      icon('search'), 'Choose a release') : null,
    retry ? h('button', { type: 'button', class: pickable ? 'secondary' : 'primary', onclick: (e) => act(e.currentTarget, () => link.call('POST', `/api/jobs/${encodeURIComponent(job.id)}/retry`, {}), 'Search queued') },
      icon('retry'), job.state === 'wanted' ? retryVerb(job) : 'Search again') : null,
    first === 'acquisition' ? null : h('button', { type: 'button', class: 'secondary', onclick: () => tabs.show('acquisition') }, icon('jobs'), 'See its story'),
    // From the activity, the title's own page is one step away.
    first === 'acquisition' && page ? h('a', { class: 'secondary', href: page, onclick: () => $('#detail').close() }, icon('library'), 'Open its page') : null,
    // A damaged file can be replaced by a new copy of the same quality or better.
    ready && job.imports?.length === 1 && !job.shared_file && ['movie', 'episode'].includes(request.kind)
      ? replaceButton({ job_id: job.id }, 'Replace this file', { what: `the file of ${episode ? mediaLabel(request) : title}` }) : null);
  const downloading = job.state === 'downloading';
  const progress = downloading ? h('div', { class: 'sheet-progress' },
    progressBar('Download progress'),
    h('p', {}, [`${Math.round(fractionOf(job.progress) * 100)}%`, total && `${formatBytes(Math.min(done, total))} of ${formatBytes(total)}`,
      rate && `${formatBytes(rate)}/s`, rate && total > done && `${duration((total - done) / rate)} left`].filter(Boolean).join(' · '))) : null;
  if (progress) setProgress($('.progress', progress), `sheet:${job.id}`, fractionOf(job.progress));
  // A film or an episode can be excluded from its sheet: Mynou then never fetches it again.
  if (request.tmdb_id != null && ['movie', 'episode'].includes(request.kind)) {
    const film = request.kind === 'movie';
    const scope = film ? { kind: 'movie', tmdb_id: request.tmdb_id, title, year: request.year }
      : { kind: 'episode', tmdb_id: request.tmdb_id, season: request.season, episode: request.episode, title, year: request.year };
    const read = () => titleExclusions(film ? 'movie' : 'series', request.tmdb_id).catch(() => null);
    const place = (rows) => {
      actions.querySelector('[data-exclusion]')?.remove();
      const button = exclusionButton(scope, rows, () => read().then(place));
      button.dataset.exclusion = '';
      actions.append(button);
    };
    read().then(place);
  }

  const side = h('div', {},
    sheetPoster(title, tone, artFor(request), episode ? episodeCode(request) : Number(request.year) ? String(request.year) : ''),
    h('div', { class: 'sheet-sidebar-info' },
      h('span', { class: 'chip', dataset: { tone: statusTone } }, icon(statusTone === 'bad' ? 'alert' : ready ? 'check' : JOB_ICONS[job.state] ?? 'clock'), statusText),
      traits.length ? quality(traits) : null));
  openDetail({ title, tone, side, crumb: [ready ? 'Your collection' : 'Activity', kind], eyebrow: [kind, episode ? episodeCode(request) : null].filter(Boolean).join(' · ') },
    back ? h('button', { type: 'button', class: 'text-link back', onclick: back.run }, `← ${back.label}`) : null,
    h('p', { class: 'detail-sub' }, [episode ? null : Number(request.year) ? request.year : null, ...traits].filter(Boolean).join(' · ')),
    // The chip beside the poster gives the state; a failure, or a title that waits, needs words here.
    job.state === 'wanted' ? h('p', { class: 'sheet-status' }, wantedStatus(job))
      : job.last_error ? h('p', { class: 'sheet-status', dataset: { tone: 'bad' } }, job.last_error) : null,
    progress,
    actions,
    tabs);
}

function overviewTab(job, request, entry) {
  const highlights = qualityFacts(job.release?.title).slice(0, 3);
  const synopsis = h('div');
  // The synopsis comes from TMDB, the one entry with this title's id.
  entry.then((found) => { if (found?.overview) synopsis.replaceChildren(sheetSection('Synopsis', h('p', { class: 'sheet-synopsis' }, found.overview))); });
  return [
    synopsis,
    highlights.length ? h('div', { class: 'sheet-highlights' }, highlights.map(([name, value]) => h('div', {}, h('strong', {}, value.split(' · ')[0]), h('span', {}, name)))) : null,
    request.kind === 'movie' && request.tmdb_id != null ? sheetSection('Quality for this film', titleQuality('movie', request.tmdb_id)) : null,
    // The title, year and kind head the sheet already; this says what happened to it.
    sheetSection('About this title', sheetFacts([
      ['Upgrades', job.state === 'ready' ? (job.monitored ? 'Watched for a better release' : 'Not watched') : null],
      ['Last upgrade check', job.monitored && dateTime(job.monitor_checked_at)],
      ['Requested', dateTime(job.created_at)],
      [job.state === 'ready' ? 'Added' : 'Updated', dateTime(job.updated_at)],
    ])),
  ];
}

// Import notes are "kind: sentence"; the kind picks the label.
const NOTE_LABELS = {
  plex_folder: 'Folder', folder_kept: 'Folder', folder_fallback: 'Folder',
  runtime_checked: 'Length', runtime_check_skipped: 'Length',
  subtitle_kept: 'Subtitle', subtitle_skipped: 'Subtitle',
};
function importNote(note) {
  const [kind, ...rest] = String(note).split(': ');
  const text = rest.join(': ') || kind;
  return [NOTE_LABELS[kind] ?? 'Note', text.charAt(0).toUpperCase() + text.slice(1)];
}

function filesTab(job) {
  const imports = itemsOf(job.imports);
  const subtitles = imports.length ? itemsOf(job.subtitles) : [];
  const notes = itemsOf(job.import_notes);
  const downloaded = itemsOf(job.files);
  const file = (path, tag, chip) => h('article', { class: 'sheet-file' },
    h('div', { class: 'sheet-file-title' }, h('span', { class: 'badge' }, tag), h('strong', {}, String(path).split('/').at(-1)), chip ? h('span', { class: 'chip' }, chip) : null),
    h('code', {}, path),
    h('div', { class: 'sheet-file-actions' }, copyButton(path)));
  const ext = (path) => (String(path).match(/\.([a-z0-9]{2,4})$/i)?.[1] ?? 'file').toUpperCase();
  return [
    sheetSection('Quality', sheetFacts([...qualityFacts(job.release?.title), ['Release', job.release?.title], ['Profile', job.release?.profile]])
      ?? h('p', { class: 'muted' }, 'No release recorded yet: its quality appears once Mynou picks one.')),
    sheetSection(imports.length ? 'In your library' : 'Files',
      ...(imports.length ? [...imports.map((path) => file(path, ext(path), job.imports_present === false ? 'Missing' : 'Current version')),
        ...subtitles.map((path) => file(path, ext(path), 'Subtitle'))]
        : downloaded.length ? downloaded.map((path) => file(path, ext(path), 'Downloaded'))
        : [h('p', { class: 'muted' }, 'No file yet. The files appear here once the download is imported.')]),
      job.pack_file ? h('p', { class: 'muted' }, `From the pack file ${job.pack_file}`) : null),
    notes.length ? sheetSection('How it was filed', sheetFacts(notes.map(importNote))) : null,
  ];
}

function acquisitionTab(job, request) {
  const wanted = job.state === 'wanted';
  return [
    sheetSection(request.kind === 'episode' ? 'How this episode arrived' : 'How this film arrived', storyOf(job)),
    lastSearch(job),
    sheetSection('Release and selection', sheetFacts([
      ['Release', job.release?.title], ['Profile', job.release?.profile],
      [wanted ? 'Last search' : 'Problem', job.last_error], ['Refused releases', itemsOf(job.rejected_releases)],
      ['Attempts', Number(job.attempts) ? job.attempts : null],
      ['Searched', wanted && dateTime(job.searched_at)],
      ['Out', notYetAvailable(job) && availableOn(job)],
      [!wanted ? 'Next attempt' : notYetAvailable(job) ? 'Next date check' : 'Next search', (wanted || !TERMINAL_STATES.has(job.state)) && dateTime(job.next_attempt_at)],
    ]) ?? h('p', { class: 'muted' }, 'Mynou has not picked a release yet.')),
    h('details', { class: 'sheet-diagnostics' }, h('summary', {}, 'Identifiers and diagnostics'), sheetFacts([
      ['Job ID', job.id], ['TMDB ID', request.tmdb_id], ['Transfer', job.download_id], ['Upgrade job', job.pending_upgrade_id],
      ['Requester account', job.requester?.account_id], ['Pack file', job.pack_file],
    ], 'mono')),
  ];
}
