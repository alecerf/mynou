import { jobLabel, notYetAvailable, availableOn, formatBytes, dateTime, toneOf, mediaLabel, JOB_ICONS, jobTone } from './format.js';
import { $, h, icon } from './dom.js';
import { Motion } from './motion.js';
import { quality, openDetail, act, toast, skeleton, copyButton, catalogEntry } from './components.js';
import { link } from './link.js';
import { openReleases, requestSearch, episodeSearch, searchable } from './releases.js';
import { titleQuality } from './quality.js';
import { keyOf, exclusionButton } from './exclusions.js';
import { replaceButton, startCheck } from './damaged.js';
import { titleHistory } from './history.js';
import { titleHref, artUrl, qualityTags } from './titles.js';

// A title's own page: a film at #library/movie/ID, a series at
// #library/series/ID, and an episode on its series' page at
// #library/series/ID/s01e02, scrolled to and marked. The page reads one
// answer of the service (GET /api/library/titles/KIND/ID) and paints each
// part from it; a part is painted again only when what it shows changed.

const page = {
  key: '', target: null, detail: null, generation: 0, loading: false, stale: false,
  painted: new Map(), open: new Set(), expanded: new Set(), el: null, back: null, parts: null, sections: null, profile: null,
};

const pad = (n) => String(n).padStart(2, '0');
const plural = (n, one, many = `${one}s`) => `${n} ${n === 1 ? one : many}`;
const code = (season, episode) => `S${pad(season)}E${pad(episode)}`;
const today = () => new Date().toISOString().slice(0, 10);
const airDay = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium', timeZone: 'UTC' });
const airDate = (day) => (day ? airDay.format(new Date(`${day}T00:00:00Z`)) : '');
const dayFormat = new Intl.DateTimeFormat(undefined, { dateStyle: 'medium' });
const dayOf = (seconds) => (Number(seconds) ? dayFormat.format(Number(seconds) * 1000) : '–');
const film = () => page.detail?.kind !== 'series';
/** The job of a film the library lacks: the request it shows, else the newest. */
const requestOf = (d) => d.history.find((job) => job.id === d.title?.requested?.job_id) ?? d.history[0];
const nameOf = (detail) => detail?.title?.title ?? detail?.request?.title ?? 'Untitled';
const tmdbOf = (detail) => detail?.title?.tmdb_id ?? detail?.request?.tmdb_id ?? null;

/** Shows the title `target` names ({ kind, id, season?, episode? }) in `el`.
    `back` is { href, run }: the address of the library and, when the page
    was opened from it, the way back to the same place. */
export function showTitle(el, target, back) {
  const key = `${target.kind}/${target.id}`;
  page.back = back;
  // The same page painted again, as the service pushed news: it stays as it is.
  if (page.key === key && page.el === el && page.parts) {
    paintBack();
    return;
  }
  Object.assign(page, { key, target, detail: null, loading: false, stale: false, el, profile: null, sections: null });
  page.generation += 1;
  page.painted.clear();
  page.open.clear();
  page.expanded.clear();
  build();
  load();
}

/** Reads the title again, as the library changed. */
export function refreshTitle() {
  if (!page.key) return;
  if (page.loading) { page.stale = true; return; }
  load();
}

export function leaveTitle() {
  page.key = '';
  page.generation += 1;
  page.parts = null;
}

/** The element a page change animates. */
export const titleElement = () => page.el;

async function load() {
  const generation = page.generation;
  const { kind, id } = page.target;
  page.loading = true;
  try {
    const detail = await link.call('GET', `/api/library/titles/${kind}/${encodeURIComponent(id)}`);
    if (generation !== page.generation) return;
    const first = !page.detail;
    page.detail = detail;
    paint(first);
  } catch (error) {
    if (generation !== page.generation) return;
    if (!page.detail) paintMissing(/unknown/i.test(error.message) ? 'Mynou knows nothing of this title: it is neither in the library nor requested.' : error.message);
  } finally {
    if (generation === page.generation) {
      page.loading = false;
      if (page.stale) { page.stale = false; load(); }
    }
  }
}

// ------------------------------------------------------------- the frame --

function build() {
  const el = page.el;
  const parts = {
    back: h('a', { class: 'text-link back', href: '#library' }, '← Library'),
    backdrop: h('div', { class: 'title-backdrop', 'aria-hidden': 'true' }),
    poster: h('div', { class: 'cover title-poster' }, h('span', { class: 'cover-title' })),
    eyebrow: h('p', { class: 'eyebrow' }),
    name: h('h1', { class: 'title-name', tabindex: '-1' }),
    meta: h('p', { class: 'title-meta' }),
    status: h('div', { class: 'title-status' }),
    overview: h('p', { class: 'title-overview', hidden: true }),
    actions: h('div', { class: 'title-actions' }),
    figures: h('dl', { class: 'summary-strip title-figures', hidden: true }),
    alerts: h('div', { class: 'alerts title-alerts' }),
    main: h('div', { class: 'title-sections' }, skeleton('lines', 6)),
  };
  page.parts = parts;
  el.replaceChildren(parts.back,
    h('header', { class: 'title-hero' }, parts.backdrop, parts.poster,
      h('div', { class: 'title-heading' }, parts.eyebrow, parts.name, parts.meta, parts.status, parts.overview, parts.actions)),
    parts.alerts, parts.figures, parts.main);
  delete el.dataset.missing;
  paintBack();
  const { kind, id } = page.target;
  parts.eyebrow.textContent = kind === 'series' ? 'Series' : kind === 'movie' ? 'Film' : 'Title';
  parts.name.textContent = '…';
  art(kind, id);
}

function paintBack() {
  const link = page.parts?.back;
  if (!link) return;
  link.href = page.back?.href ?? '#library';
  link.onclick = page.back?.run ? (event) => { event.preventDefault(); page.back.run(); } : null;
}

/** The poster beside the title and the still behind it, when the catalog has them. */
function art(kind, id) {
  const { poster, backdrop } = page.parts;
  const url = artUrl(kind, id);
  if (!url) return;
  const image = h('img', { class: 'cover-art', alt: '', decoding: 'async', src: url });
  image.addEventListener('load', () => poster.classList.add('has-art'), { once: true });
  image.addEventListener('error', () => image.remove(), { once: true });
  poster.prepend(image);
  const still = h('img', { alt: '', decoding: 'async', src: artUrl(kind, id, true) });
  still.addEventListener('load', () => backdrop.classList.add('has-art'), { once: true });
  still.addEventListener('error', () => still.remove(), { once: true });
  backdrop.replaceChildren(still);
}

function paintMissing(message) {
  const parts = page.parts;
  page.el.dataset.missing = '';
  parts.name.textContent = 'Not found';
  parts.main.replaceChildren(h('p', { class: 'muted' }, message));
  document.title = 'Library · Mynou';
}

/** Paints a part only when what it shows changed since. A control that had
    the focus gives it to the control that takes its place. */
function part(name, value, paintIt) {
  const text = JSON.stringify(value);
  if (page.painted.get(name) === text) return;
  page.painted.set(name, text);
  const active = page.el.contains(document.activeElement) ? document.activeElement : null;
  const row = active?.closest('[data-key]')?.dataset.key;
  const kind = active?.classList[0];
  paintIt();
  if (!active || active.isConnected || !kind) return;
  const scope = row ? page.el.querySelector(`[data-key="${CSS.escape(row)}"]`) : page.el;
  scope?.querySelector(`.${CSS.escape(kind)}`)?.focus({ preventScroll: true });
}

function paint(first) {
  const d = page.detail;
  const parts = page.parts;
  const name = nameOf(d);
  document.title = `${name} · Mynou`;
  if (first) {
    parts.name.textContent = name;
    const poster = parts.poster;
    poster.dataset.tone = toneOf(name, 8);
    $('.cover-title', poster).textContent = name;
    parts.main.replaceChildren();
    page.sections = {};
    for (const key of film() ? ['files', 'settings', 'history', 'earlier'] : ['seasons', 'settings', 'history', 'earlier']) {
      page.sections[key] = h('section', { class: 'detail-section', dataset: { part: key } });
      parts.main.append(page.sections[key]);
    }
    overview(d);
    Motion.arrive?.([...parts.main.children]);
  }
  part('meta', [d.title, d.request], () => paintMeta(d));
  part('status', [d.state, d.title, d.exclusions.length, d.replacements.length, requestOf(d)?.state], () => paintStatus(d));
  part('actions', [d.state, d.title, d.exclusions, d.versions.map((v) => [v.id, v.damaged]), d.series.map((s) => s.id), requestOf(d)?.id, requestOf(d)?.state, requestOf(d)?.download_id], () => paintActions(d));
  part('alerts', [d.series.map((s) => s.last_error), requestOf(d)?.last_error, d.state], () => paintAlerts(d));
  part('figures', [d.title, d.versions.length], () => paintFigures(d));
  if (film()) part('files', [d.versions, d.replacements, d.damaged], () => paintFiles(d));
  else part('seasons', [d.episodes, d.versions, d.series, d.exclusions, d.damaged, d.title?.seasons], () => paintSeasons(d));
  part('settings', [d.series, d.versions.map((v) => [v.id, v.monitored]), tmdbOf(d)], () => paintSettings(d));
  part('history', d.kind === 'series' ? [d.kind, tmdbOf(d)] : [tmdbOf(d), d.history.map((job) => [job.id, job.state])], () => paintHistory(d));
  part('earlier', [d.versions.map((v) => v.id)], () => paintEarlier(d));
  reveal(first);
}

function overview(d) {
  const tmdb = tmdbOf(d);
  if (tmdb == null) return;
  const request = { kind: d.kind === 'series' ? 'series' : 'movie', tmdb_id: tmdb, title: nameOf(d), year: d.request?.year };
  catalogEntry(request).then((found) => {
    const text = found?.overview;
    if (!text || !page.parts) return;
    page.parts.overview.textContent = text;
    page.parts.overview.hidden = false;
  });
}

// --------------------------------------------------------------- heading --

function paintMeta(d) {
  const row = d.title;
  const year = Number(row?.year ?? d.request?.year);
  const tags = row && d.kind !== 'series' ? qualityTags(row) : [];
  page.parts.meta.textContent = [year || null,
    row && d.kind === 'series' && row.episodes ? `${row.episodes.have} of ${row.episodes.total} episodes` : null,
    row?.size_bytes ? formatBytes(row.size_bytes) : null, ...tags].filter(Boolean).join(' · ');
}

/** What a page says of a title first: [text, tone, icon]. */
function statuses(d) {
  const row = d.title;
  if (!row || row.requested) {
    if (row?.excluded === 'title') return [['Excluded', '', 'block']];
    let job = requestOf(d) ?? { state: d.state };
    if (row?.requested?.state === 'waiting') return [['Waiting for disk space', 'warn', 'clock']];
    // As the library says: a failure that is tried again is still looked for,
    // and a file that Plex has yet to list is being added.
    const told = row?.requested?.state;
    if ((told === 'wanted' && job.state === 'failed') || told === 'importing') job = { ...job, state: told };
    const out = notYetAvailable(job) ? `: out ${availableOn(job)}` : '';
    return [[`${jobLabel(job)}${out}`, jobTone(job.state), JOB_ICONS[job.state] ?? 'clock']];
  }
  const list = [d.state === 'tracked' ? ['Followed: nothing downloaded yet', 'accent', 'clock'] : ['In your library', 'ok', 'check']];
  if (row.damaged) list.push([`${plural(row.damaged, 'damaged file')}`, 'bad', 'alert']);
  if (row.missing_files) list.push([`${plural(row.missing_files, 'file')} missing from the disk`, 'bad', 'alert']);
  if (row.busy === 'replacement') list.push(['Replacement on its way', 'accent', 'retry']);
  if (row.busy === 'upgrade') list.push(['Upgrade on its way', 'accent', 'down']);
  const episodes = row.episodes ?? {};
  if (episodes.downloading) list.push([`Downloading ${plural(episodes.downloading, 'episode')}`, 'accent', 'down']);
  if (episodes.missing) list.push([`${plural(episodes.missing, 'episode')} missing`, 'warn', 'alert']);
  if (row.cutoff === 'below') list.push(['Below its profile\'s goal', 'warn', 'quality']);
  if (row.excluded === 'title') list.push(['Excluded', '', 'block']);
  else if (row.excluded === 'part') list.push(['Partly excluded', '', 'block']);
  if (d.kind === 'series') {
    if (row.follow === 'all') list.push(['Following every episode', '', 'sync']);
    else if (row.follow === 'future') list.push(['Following new episodes', '', 'sync']);
    else if (row.follow === 'none') list.push(['Not followed', '', 'pause']);
  }
  return list;
}

function paintStatus(d) {
  page.parts.status.replaceChildren(...statuses(d).map(([text, tone, mark]) =>
    h('span', { class: 'chip', dataset: { tone } }, icon(mark), text)));
}

function paintAlerts(d) {
  const notes = [];
  for (const record of d.series) if (record.last_error) notes.push(record.last_error);
  const job = requestOf(d);
  if ((!d.title || d.title.requested) && job?.last_error) notes.push(job.last_error);
  page.parts.alerts.replaceChildren(...notes.map((note) => h('p', { class: 'alert' }, icon('alert'), h('span', {}, note))));
}

function paintFigures(d) {
  const row = d.title;
  const strip = page.parts.figures;
  strip.hidden = !row || Boolean(row.requested);
  if (strip.hidden) return;
  const tiles = d.kind === 'series'
    ? [['Episodes', row.episodes ? `${row.episodes.have} / ${row.episodes.total}` : '–'], ['Missing', row.episodes?.missing ?? 0],
      ['Upcoming', row.episodes?.upcoming ?? 0], ['On disk', formatBytes(row.size_bytes)], ['Profile', row.profile ?? 'Default']]
    : [['On disk', formatBytes(row.size_bytes)], ['Quality', qualityTags(row).join(' · ') || 'Unknown'], ['Profile', row.profile ?? 'Default'],
      ['Added', dayOf(row.added_at)], ['Last import', dayOf(row.imported_at)]];
  strip.replaceChildren(...tiles.map(([term, value]) => h('div', { class: 'stat' }, h('dt', {}, term), h('dd', {}, String(value)))));
}

// --------------------------------------------------------------- actions --

const button = (className, mark, text, run) =>
  h('button', { type: 'button', class: className, onclick: (event) => act(event.currentTarget, run) }, icon(mark), h('span', {}, text));

/** The exclusions of this title, keyed as the exclusion buttons read them. */
const exclusionRows = (d) => new Map(d.exclusions.map((row) => [keyOf(row), row]));

/** The job of a version, from the history when it is there. */
async function jobOf(id) {
  return page.detail?.history.find((job) => job.id === id) ?? link.call('GET', `/api/jobs/${encodeURIComponent(id)}`);
}

/** Searches the indexers for another release of a version; the one chosen
    upgrades it. The current file stays until the new one is imported. */
async function upgradeSearch(versionId, title) {
  const job = await jobOf(versionId);
  const request = { ...job.request, source_path: null, source_url: null };
  openReleases(title, {
    ...requestSearch(request),
    grab: (candidate) => link.call('POST', `/api/library/${encodeURIComponent(versionId)}/upgrade`, { candidate_id: candidate }),
  });
}

const titleScope = (d) => {
  const year = Number(d.request?.year);
  return { kind: d.kind === 'series' ? 'series' : 'movie', tmdb_id: Number(tmdbOf(d)), title: nameOf(d), ...(year ? { year } : {}) };
};

function paintActions(d) {
  const tmdb = tmdbOf(d);
  const name = nameOf(d);
  const list = [];
  if (d.kind === 'series') {
    if (d.series.length) {
      list.push(button('primary', 'search', 'Look for missing episodes', async () => {
        let submitted = 0;
        for (const record of d.series) {
          const reply = await link.call('POST', `/api/series/${encodeURIComponent(record.id)}/refresh`, {});
          submitted += Number(reply?.submitted) || 0;
        }
        toast(submitted ? `${plural(submitted, 'episode')} requested` : 'Checked: no aired episode is left to request');
        refreshTitle();
      }));
    }
    if (tmdb != null && d.title?.files) list.push(button('secondary', 'shield', 'Check for damaged files', () => startCheck(titleScope(d))));
    if (tmdb != null && d.title?.damaged) list.push(replaceButton(titleScope(d), 'Replace damaged files', { what: `the damaged files of ${name}` }));
  } else {
    const version = d.versions[0];
    if (version) {
      list.push(button('primary', 'search', d.title?.cutoff === 'below' ? 'Search for an upgrade' : 'Choose another release', () => upgradeSearch(version.id, name)));
      if (version.damaged && d.versions.length === 1) {
        list.push(replaceButton({ job_id: version.id }, 'Replace the damaged file', { what: `the file of ${name}` }));
      }
      if (tmdb != null) list.push(button('secondary', 'shield', 'Check for damage', () => startCheck(titleScope(d))));
    } else {
      const job = requestOf(d);
      const idle = job && ['failed', 'cancelled', 'wanted'].includes(job.state);
      // A download under way keeps its release until the request is given up.
      if (job && searchable(job) && (idle || !job.download_id)) {
        list.push(h('button', { type: 'button', class: 'primary', onclick: () => openReleases(mediaLabel(job.request), requestSearch(job.request)) },
          icon('search'), h('span', {}, 'Choose a release')));
      }
      if (idle) {
        list.push(button('secondary', 'retry', job.state === 'wanted' ? 'Search now' : 'Search again', async () => {
          await link.call('POST', `/api/jobs/${encodeURIComponent(job.id)}/retry`, {});
          toast('Search queued');
          refreshTitle();
        }));
      }
    }
  }
  if (tmdb != null) list.push(exclusionButton(titleScope(d), exclusionRows(d), refreshTitle));
  page.parts.actions.replaceChildren(...list);
}

// ----------------------------------------------------------------- files --

const heading = (text, note) => h('header', { class: 'part-heading' }, h('h2', {}, text), note ? h('p', { class: 'hint' }, note) : null);

const cutoffText = { reached: 'Reached', below: 'Not reached: upgrades are looked for', unknown: 'Unknown' };

/** The facts of one version: its files, quality, release and profile. */
function versionFacts(version) {
  return h('dl', { class: 'fact-grid' }, [
    ['Size', formatBytes(version.size_bytes)],
    ['Quality', qualityTags(version).join(' · ') || 'Unknown'],
    ['Languages', (version.languages ?? []).map((l) => String(l).toUpperCase()).join(', ')],
    ['Profile', version.profile],
    ['Profile goal', cutoffText[version.cutoff]],
    ['Imported', dateTime(version.imported_at)],
    ['Upgrades', version.monitored ? 'Watched' : 'Not watched'],
  ].filter(([, value]) => value).map(([term, value]) => h('div', {}, h('dt', {}, term), h('dd', {}, value))));
}

function fileCard(version, replacing) {
  const chips = [];
  if (!version.present) chips.push(h('span', { class: 'chip', dataset: { tone: 'bad' } }, icon('alert'), 'Missing from the disk'));
  if (version.damaged) chips.push(h('span', { class: 'chip', dataset: { tone: 'bad' } }, icon('alert'), 'Damaged'));
  if (replacing) chips.push(h('span', { class: 'chip' }, icon('retry'), 'Replacement on its way'));
  else if (version.pending_id) chips.push(h('span', { class: 'chip' }, icon('down'), 'Upgrade on its way'));
  if (version.baseline_required) chips.push(h('span', { class: 'chip', dataset: { tone: 'warn' } }, 'Release not recorded'));
  const tracks = h('div', { class: 'tracks' });
  const files = (version.imports ?? []).map((path) => h('div', { class: 'file-path' },
    h('code', {}, path), copyButton(path)));
  const card = h('article', { class: 'version' },
    h('div', { class: 'version-head' }, h('strong', {}, version.release_title ?? String(version.imports?.[0] ?? '').split('/').at(-1)), ...chips),
    versionFacts(version),
    ...files,
    (version.subtitles ?? []).length ? h('p', { class: 'hint' }, `${plural(version.subtitles.length, 'subtitle')} beside the file`) : null,
    tracks);
  if (version.present) readTracks(version.id, tracks);
  return card;
}

const channelsText = (n) => ({ 1: 'mono', 2: 'stereo', 6: '5.1', 8: '7.1' })[n] ?? (n ? `${n} channels` : '');
const languageName = (() => {
  const names = typeof Intl.DisplayNames === 'function' ? new Intl.DisplayNames(['en'], { type: 'language' }) : null;
  return (code) => {
    if (!code || code === 'und') return 'Unknown language';
    try { return names?.of(code) ?? code; } catch { return code; }
  };
})();

/** What the files hold, read from the files themselves: video, audio and subtitles. */
function readTracks(id, into) {
  into.replaceChildren(h('p', { class: 'hint' }, 'Reading the tracks…'));
  link.call('GET', `/api/library/${encodeURIComponent(id)}/media`).then((media) => {
    const rows = [];
    for (const file of media.files ?? []) {
      if (file.error) { rows.push(['File', file.error]); continue; }
      for (const video of file.video ?? []) {
        rows.push(['Video', [String(video.codec).toUpperCase(), video.width && video.height ? `${video.width}×${video.height}` : null].filter(Boolean).join(' · ')]);
      }
      const audio = (file.audio ?? []).map((track) => [languageName(track.language), channelsText(track.channels), String(track.codec).toUpperCase()].filter(Boolean).join(' '));
      if (audio.length) rows.push(['Audio', audio.join('\n')]);
      if (file.duration_seconds) rows.push(['Length', `${Math.round(file.duration_seconds / 60)} min`]);
    }
    const subtitles = (media.subtitles ?? []).map((s) => [languageName(s.language), s.forced ? 'forced' : null, s.sdh ? 'SDH' : null].filter(Boolean).join(' '));
    if (subtitles.length) rows.push(['Subtitles', subtitles.join('\n')]);
    into.replaceChildren(rows.length ? h('dl', { class: 'fact-grid tracks-grid' }, rows.map(([term, value]) => h('div', {}, h('dt', {}, term), h('dd', {}, value))))
      : h('p', { class: 'hint' }, 'No track could be read.'));
  }, (error) => into.replaceChildren(h('p', { class: 'hint' }, `Tracks unavailable: ${error.message}`)));
}

function paintFiles(d) {
  const section = page.sections.files;
  const replacing = new Set(d.replacements.map((r) => r.job_id));
  section.replaceChildren(heading('Files', d.versions.length ? null : 'Nothing is in the library yet.'),
    ...d.versions.map((version) => fileCard(version, replacing.has(version.id))));
}

// ----------------------------------------------------- seasons, episodes --

/** The record that follows `season`, for an episode search. */
const recordFor = (d, season) => d.series.find((r) => r.season === season) ?? d.series.find((r) => !r.season) ?? d.series[0] ?? null;

const EPISODE_STATES = {
  have: ['In your library', 'ok', 'check'],
  missing: ['Missing', 'warn', 'alert'],
  wanted: ['Wanted: searched again later', 'warn', 'clock'],
  downloading: ['On its way', 'accent', 'down'],
  upcoming: ['Not aired yet', '', 'clock'],
  unfollowed: ['Not followed', '', 'pause'],
};

function episodeState(episode, version) {
  if (version?.damaged) return ['Damaged', 'bad', 'alert'];
  if (version && !version.present) return ['Missing from the disk', 'bad', 'alert'];
  const [text, tone, mark] = EPISODE_STATES[episode.state] ?? EPISODE_STATES.missing;
  if (episode.excluded && episode.state !== 'have') return ['Excluded: never fetched', '', 'block'];
  if (episode.state === 'upcoming' && episode.air_date) return [`Airs ${airDate(episode.air_date)}`, '', 'clock'];
  return [text, tone, mark];
}

function paintSeasons(d) {
  const section = page.sections.seasons;
  const versions = new Map(d.versions.filter((v) => v.kind === 'episode').map((v) => [`${v.season}:${v.episode}`, v]));
  const seasons = new Map();
  for (const episode of d.episodes) {
    if (!seasons.has(episode.season)) seasons.set(episode.season, []);
    seasons.get(episode.season).push(episode);
  }
  const numbers = [...seasons.keys()].sort((a, b) => (a === 0) - (b === 0) || a - b);
  if (!page.painted.has('seasons:opened')) {
    page.painted.set('seasons:opened', '');
    const wanted = page.target.episode ? [page.target.season] : numbers.filter((n) => (d.title?.seasons ?? []).find((s) => s.season === n)?.missing).slice(0, 2);
    for (const n of wanted.length ? wanted : numbers.filter((n) => n > 0).slice(-1)) page.open.add(n);
  }
  const rows = exclusionRows(d);
  section.replaceChildren(heading('Seasons and episodes', d.episodes.length ? null : 'The catalog lists no episode yet.'),
    ...numbers.map((n) => seasonBlock(d, n, seasons.get(n), versions, rows)));
}

function seasonBar(tally) {
  const total = Math.max(1, tally.total);
  const share = (n) => `${(100 * n) / total}%`;
  const said = [`${tally.have} of ${tally.total} in your library`, tally.missing && `${tally.missing} missing`, tally.upcoming && `${tally.upcoming} not aired`].filter(Boolean).join(', ');
  return h('span', { class: 'season-bar', role: 'img', 'aria-label': said },
    h('span', { class: 'have', style: `width: ${share(tally.have)}` }),
    h('span', { class: 'coming', style: `width: ${share(tally.downloading)}` }),
    h('span', { class: 'missing', style: `width: ${share(tally.missing - tally.downloading)}` }));
}

function seasonBlock(d, number, episodes, versions, rows) {
  const tally = (d.title?.seasons ?? []).find((s) => s.season === number)
    ?? { total: episodes.length, have: episodes.filter((e) => e.state === 'have').length, missing: 0, downloading: 0, upcoming: 0 };
  const name = number ? `Season ${number}` : 'Specials';
  const tmdb = tmdbOf(d);
  const list = h('ol', { class: 'episode-list' });
  const tools = h('div', { class: 'season-tools' });
  const damaged = episodes.some((e) => versions.get(`${e.season}:${e.episode}`)?.damaged);
  const record = recordFor(d, number);
  if (record && tally.missing) tools.append(button('secondary small', 'search', 'Search a season pack', () => packSearch(record.id, number, `${nameOf(d)} · ${name}`)));
  if (tmdb != null && damaged) {
    tools.append(replaceButton({ kind: 'season', tmdb_id: Number(tmdb), season: number, title: nameOf(d) }, 'Replace damaged files',
      { what: `the damaged files of ${number ? `season ${number}` : 'the specials'}` }));
  }
  if (tmdb != null) tools.append(exclusionButton({ kind: 'season', tmdb_id: tmdb, season: number, title: nameOf(d), year: d.request?.year }, rows, refreshTitle));
  const block = h('details', { class: 'season', open: page.open.has(number), dataset: { season: String(number) } },
    h('summary', {},
      h('span', { class: 'season-name' }, name),
      h('span', { class: 'season-count' }, `${tally.have} / ${tally.total}`),
      seasonBar(tally),
      h('span', { class: 'season-notes' }, [
        tally.missing ? h('span', { class: 'badge', dataset: { tone: 'warn' } }, `${tally.missing} missing`) : null,
        tally.downloading ? h('span', { class: 'badge', dataset: { tone: 'accent' } }, `${tally.downloading} on the way`) : null,
        tally.upcoming ? h('span', { class: 'badge' }, `${tally.upcoming} to air`) : null,
        damaged ? h('span', { class: 'badge', dataset: { tone: 'bad' } }, 'Damaged') : null,
      ])),
    tools, list);
  // Episodes are drawn when their season opens: a long series stays light.
  const fill = () => {
    if (list.childElementCount) return;
    list.append(...episodes.map((e) => episodeRow(d, e, versions.get(`${e.season}:${e.episode}`), rows)));
  };
  if (block.open) fill();
  block.addEventListener('toggle', () => {
    if (block.open) { page.open.add(number); fill(); } else page.open.delete(number);
  });
  return block;
}

function episodeRow(d, episode, version, rows) {
  const tag = code(episode.season, episode.episode);
  const key = `${episode.season}:${episode.episode}`;
  const [text, tone, mark] = episodeState(episode, version);
  const more = h('div', { class: 'episode-more', id: `episode-${tag.toLowerCase()}-more`, hidden: true });
  const toggle = h('button', { type: 'button', class: 'episode-open', 'aria-expanded': 'false', 'aria-controls': more.id },
    h('span', { class: 'episode-code' }, tag),
    h('span', { class: 'episode-title' }, episode.title || `Episode ${episode.episode}`),
    h('span', { class: 'episode-state', dataset: { tone } }, text));
  const tmdb = tmdbOf(d);
  const label = `${nameOf(d)} ${tag}`;
  const record = recordFor(d, episode.season);
  const buttons = h('div', { class: 'buttons' });
  if (version) {
    buttons.append(h('button', { type: 'button', class: 'icon-button', title: 'Search for an upgrade', 'aria-label': `Search for an upgrade of ${tag}`,
      onclick: (event) => act(event.currentTarget, () => upgradeSearch(version.id, label)) }, icon('search')));
    if (version.damaged) buttons.append(replaceButton({ job_id: version.id }, `Replace the damaged file of ${tag}`, { compact: true, what: `the file of ${tag}` }));
  } else if (record && ['missing', 'wanted'].includes(episode.state) && !episode.excluded) {
    buttons.append(h('button', { type: 'button', class: 'icon-button', title: 'Choose a release', 'aria-label': `Choose a release for ${tag}`,
      onclick: () => openReleases(label, episodeSearch(record.id, episode.season, episode.episode)) }, icon('search')));
  }
  if (tmdb != null) {
    buttons.append(exclusionButton({ kind: 'episode', tmdb_id: tmdb, season: episode.season, episode: episode.episode, title: nameOf(d), year: d.request?.year },
      rows, refreshTitle, { compact: true }));
  }
  const row = h('li', { class: 'episode', id: `episode-${tag.toLowerCase()}`, dataset: { key, state: episode.state } },
    h('div', { class: 'episode-line' },
      h('span', { class: 'row-state', dataset: { tone } }, icon(mark)),
      toggle,
      h('span', { class: 'episode-air' }, airDate(episode.air_date)),
      version ? quality(qualityTags(version).slice(0, 2)) : h('span'),
      h('span', { class: 'episode-size' }, version ? formatBytes(version.size_bytes) : ''),
      buttons),
    more);
  const expand = (open) => {
    toggle.setAttribute('aria-expanded', String(open));
    more.hidden = !open;
    if (open) { page.expanded.add(key); if (!more.childElementCount) episodeMore(d, episode, version, more); } else page.expanded.delete(key);
  };
  toggle.addEventListener('click', () => expand(more.hidden));
  row._expand = expand;
  if (page.expanded.has(key)) expand(true);
  return row;
}

/** An episode's file, tracks and history, read when it is opened. */
function episodeMore(d, episode, version, into) {
  const tmdb = tmdbOf(d);
  const subject = tmdb != null ? { kind: 'episode', tmdb_id: tmdb, season: episode.season, episode: episode.episode } : version ? { job: version.id } : null;
  const share = titleHref('series', d.id, episode.season, episode.episode);
  // What an episode without a file lacks is left out, not written as "null".
  into.replaceChildren(...[
    version ? versionFacts(version) : null,
    ...(version?.imports ?? []).map((path) => h('div', { class: 'file-path' }, h('code', {}, path), copyButton(path))),
    version?.release_title ? h('p', { class: 'release-title' }, version.release_title) : null,
    version?.present ? (() => { const tracks = h('div', { class: 'tracks' }); readTracks(version.id, tracks); return tracks; })() : null,
    h('h3', { class: 'episode-history-title' }, 'History'),
    titleHistory(subject, { empty: 'Mynou has not looked for this episode yet.' }),
    share ? h('a', { class: 'text-link', href: share }, 'Link to this episode') : null,
  ].filter(Boolean));
}

/** Looks for a pack of the whole season and, once the owner agrees, downloads it. */
async function packSearch(seriesId, season, title) {
  const path = `/api/series/${encodeURIComponent(seriesId)}/pack-search`;
  const body = h('div', { class: 'sheet' }, h('p', { class: 'detail-sub searching' }, 'Searching the indexers for a pack of this season…'));
  openDetail(`${title}: a season pack`, body);
  let report;
  try {
    report = await link.call('POST', path, { season });
  } catch (error) {
    body.replaceChildren(h('p', { class: 'error' }, error.message));
    return;
  }
  const chosen = (report.accepted ?? []).find((c) => c.id === report.selected_candidate_id);
  if (report.scope_empty) { body.replaceChildren(h('p', { class: 'muted' }, 'Nothing of this season is missing.')); return; }
  if (!chosen) {
    const seen = (report.accepted ?? []).length + (report.rejected ?? []).length;
    body.replaceChildren(h('p', { class: 'muted' }, seen ? `No pack fits: ${plural(seen, 'release')} looked at. Each episode can still be searched on its own.` : 'No pack found. Each episode can still be searched on its own.'));
    return;
  }
  const mapped = (report.mapping ?? []).length;
  const take = h('button', { type: 'button', class: 'primary' }, icon('down'), 'Download this pack');
  take.addEventListener('click', () => act(take, async () => {
    await link.call('POST', path, { season, apply: true, scope_id: report.scope_id, candidate_id: report.selected_candidate_id });
    $('#detail').close();
    toast('Download started');
    refreshTitle();
  }));
  body.replaceChildren(
    h('p', { class: 'release-title' }, chosen.title ?? ''),
    h('p', { class: 'muted' }, `It holds ${plural(mapped, 'missing episode')}${chosen.size_bytes ? ` · ${formatBytes(chosen.size_bytes)}` : ''}. The episodes already in your library stay as they are.`),
    h('div', { class: 'actions' }, h('button', { type: 'button', class: 'secondary', onclick: () => $('#detail').close() }, 'Not now'), take));
}

/** Opens the season of the episode the address names, scrolls to it and marks it. */
function reveal(first) {
  const { season, episode } = page.target ?? {};
  if (!episode || page.detail?.kind !== 'series') {
    if (first) page.parts?.name.focus({ preventScroll: true });
    return;
  }
  const block = page.el.querySelector(`.season[data-season="${season}"]`);
  if (!block) return;
  if (!block.open) block.open = true;
  page.open.add(season);
  block.dispatchEvent(new Event('toggle'));
  const row = block.querySelector(`.episode[data-key="${season}:${episode}"]`);
  if (!row) return;
  for (const other of page.el.querySelectorAll('.episode.is-target')) other.classList.remove('is-target');
  row.classList.add('is-target');
  row._expand?.(true);
  requestAnimationFrame(() => {
    row.scrollIntoView({ block: 'center', behavior: first ? 'instant' : 'smooth' });
    row.querySelector('.episode-open')?.focus({ preventScroll: true });
  });
}

// -------------------------------------------------------------- settings --

function setting(labelText, hint, control) {
  const toggle = control.type === 'checkbox';
  return h('div', { class: toggle ? 'setting-row toggle' : 'setting-row' },
    h('div', { class: 'setting-label' }, h('span', {}, labelText), hint ? h('p', { class: 'hint' }, hint) : null), control);
}

function followControl(d) {
  const records = d.series;
  const row = d.title;
  const current = row?.follow ?? 'none';
  const select = h('select', { 'aria-label': 'Episodes Mynou fetches' },
    h('option', { value: 'all', selected: current === 'all' }, 'Every episode'),
    h('option', { value: 'future', selected: current === 'future' }, 'New episodes only'),
    h('option', { value: 'none', selected: current === 'none' }, 'None: not followed'));
  select.addEventListener('change', async () => {
    select.disabled = true;
    try {
      if (!records.length) {
        await link.call('POST', '/api/series', { request: { kind: 'series', title: nameOf(d), tmdb_id: Number(tmdbOf(d)), ...(Number(d.request?.year) ? { year: Number(d.request.year) } : {}) },
          future_only: select.value === 'future', enabled: select.value !== 'none' });
      } else {
        for (const record of records) {
          const change = select.value === 'none' ? { enabled: false }
            : { enabled: true, start_date: select.value === 'all' ? null : record.start_date ?? today() };
          await link.call('POST', `/api/series/${encodeURIComponent(record.id)}/monitor`, change);
        }
      }
      toast(select.value === 'none' ? 'No longer followed: what is in the library stays' : 'Following saved');
      refreshTitle();
    } catch (error) {
      select.value = current;
      toast(error.message, 'bad');
    } finally {
      select.disabled = false;
    }
  });
  return setting('Follow', records.length ? 'Which episodes Mynou looks for on its own.' : 'Episodes of this series were requested one by one.', select);
}

function specialsControl(d) {
  const box = h('input', { type: 'checkbox', class: 'switch', checked: d.series.some((r) => r.include_specials), 'aria-label': 'Include the specials' });
  box.addEventListener('change', async () => {
    box.disabled = true;
    try {
      for (const record of d.series) await link.call('POST', `/api/series/${encodeURIComponent(record.id)}/monitor`, { include_specials: box.checked });
      toast(box.checked ? 'Specials are looked for too' : 'Specials are left out');
      refreshTitle();
    } catch (error) {
      box.checked = !box.checked;
      toast(error.message, 'bad');
    } finally { box.disabled = false; }
  });
  return setting('Specials', 'Episodes of season 0, such as extras.', box);
}

function upgradesControl(version) {
  const box = h('input', { type: 'checkbox', class: 'switch', checked: Boolean(version.monitored), 'aria-label': 'Watch for a better release' });
  box.addEventListener('change', async () => {
    box.disabled = true;
    try {
      await link.call('POST', `/api/library/${encodeURIComponent(version.id)}/monitor`, { enabled: box.checked });
      toast(box.checked ? 'Watched for a better release' : 'No longer watched for upgrades');
      refreshTitle();
    } catch (error) {
      box.checked = !box.checked;
      toast(error.message, 'bad');
    } finally { box.disabled = false; }
  });
  return setting('Upgrades', 'Whether Mynou looks for a better release on its own, up to the goal of the profile.', box);
}

function paintSettings(d) {
  const section = page.sections.settings;
  const tmdb = tmdbOf(d);
  if (!page.profile && tmdb != null) page.profile = titleQuality(d.kind === 'series' ? 'series' : 'movie', tmdb);
  const records = d.series;
  const facts = records.length ? h('dl', { class: 'fact-grid' }, [
    ['Last check', dateTime(Math.max(...records.map((r) => Number(r.checked_at) || 0)))],
    ['Next check', dateTime(Math.min(...records.map((r) => Number(r.next_check_at) || Infinity)))],
    ['From', records.map((r) => r.start_date).filter(Boolean).join(', ')],
  ].filter(([, value]) => value).map(([term, value]) => h('div', {}, h('dt', {}, term), h('dd', {}, value)))) : null;
  const rows = [
    d.kind === 'series' && (records.length || tmdb != null) ? followControl(d) : null,
    records.length ? specialsControl(d) : null,
    d.kind !== 'series' && d.versions[0] ? upgradesControl(d.versions[0]) : null,
  ].filter(Boolean);
  section.replaceChildren(...[heading('Settings'), rows.length ? h('div', { class: 'setting-list' }, rows) : null, page.profile, facts].filter(Boolean));
  section.hidden = section.childElementCount < 2;
}

// --------------------------------------------------------------- history --

function paintHistory(d) {
  const section = page.sections.history;
  const tmdb = tmdbOf(d);
  if (d.kind === 'series') {
    const hint = 'Where each episode came from: who asked for it, the release and each step to the library. An episode shows its own when opened.';
    if (tmdb == null) { section.replaceChildren(heading('History', hint)); return; }
    const show = h('button', { type: 'button', class: 'secondary' }, icon('jobs'), 'Show every episode');
    show.addEventListener('click', () => show.replaceWith(titleHistory({ kind: 'series', tmdb_id: tmdb }, { episodes: true, empty: 'Mynou has no record of how these episodes arrived.' })));
    section.replaceChildren(heading('History', hint), show);
    return;
  }
  const subject = tmdb != null && d.kind === 'movie' ? { kind: 'movie', tmdb_id: tmdb } : d.history[0] ? { job: d.history[0].id } : null;
  section.replaceChildren(heading('History', 'Where it came from: who asked for it, the release and each step to the library, for every version.'),
    titleHistory(subject, { empty: 'Mynou has no record of how this title arrived.' }));
}

// ------------------------------------------------------ earlier versions --

/** Files an upgrade replaced and that are still on the disk. Deleting them
    frees space; the version in the library is never touched. */
function paintEarlier(d) {
  const section = page.sections.earlier;
  const ids = new Set(d.versions.map((v) => v.id));
  if (!ids.size) { section.hidden = true; return; }
  section.hidden = false;
  const body = h('div', {});
  const details = h('details', { class: 'earlier' }, h('summary', {}, 'Earlier versions still on the disk'), body);
  details.addEventListener('toggle', () => {
    if (!details.open || body.childElementCount) return;
    body.replaceChildren(skeleton('lines', 2));
    link.call('GET', '/api/library/earlier').then((answer) => {
      const entries = (answer.earlier ?? []).filter((entry) => ids.has(entry.replaced_by));
      body.replaceChildren(...(entries.length ? entries.map(earlierEntry)
        : [h('p', { class: 'hint' }, answer.limited ? 'None found in the part of the library searched.' : 'None: nothing to free up here.')]));
    }, (error) => body.replaceChildren(h('p', { class: 'error' }, error.message)));
  });
  section.replaceChildren(details);
}

function earlierEntry(entry) {
  const files = entry.earlier_files ?? [];
  const remove = h('button', { type: 'button', class: 'secondary small danger' }, icon('trash'), h('span', {}, `Delete ${formatBytes(entry.bytes)}…`));
  remove.addEventListener('click', () => confirmDelete(entry, files));
  return h('article', { class: 'version earlier-version' },
    h('div', { class: 'version-head' }, h('strong', {}, entry.release?.title ?? mediaLabel(entry.request)), h('span', { class: 'hint' }, formatBytes(entry.bytes))),
    ...files.map((file) => h('div', { class: 'file-path' }, h('code', {}, file.path), h('span', { class: 'hint' }, formatBytes(file.bytes)))),
    h('div', { class: 'actions' }, remove));
}

function confirmDelete(entry, files) {
  const remove = h('button', { type: 'submit', class: 'destructive' }, icon('trash'), `Delete ${formatBytes(entry.bytes)}`);
  const form = h('form', { class: 'sheet' },
    h('p', { class: 'muted' }, 'These files leave the disk for good. The version that replaced them stays in your library.'),
    h('ul', { class: 'file-list' }, files.map((file) => h('li', {}, h('code', {}, file.path), ' · ', formatBytes(file.bytes)))),
    h('div', { class: 'actions' }, h('button', { type: 'button', class: 'secondary', onclick: () => $('#detail').close() }, 'Keep them'), remove));
  form.addEventListener('submit', (event) => {
    event.preventDefault();
    act(remove, async () => {
      const result = await link.call('POST', `/api/library/${encodeURIComponent(entry.id)}/delete-earlier`, {});
      $('#detail').close();
      toast(`${formatBytes(result.freed_bytes)} freed`);
      page.painted.delete('earlier');
      if (page.detail) paintEarlier(page.detail);
    });
  });
  openDetail(`Delete the earlier version of ${mediaLabel(entry.request)}?`, form);
}
