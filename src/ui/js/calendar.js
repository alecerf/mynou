import { $, h, icon } from './dom.js';
import { openDetail } from './components.js';
import { link } from './link.js';
import { data, views, currentParam, currentView } from './store.js';
import { titleHref, artUrl } from './titles.js';
import { toneOf } from './format.js';

// Calendar: what comes out, day by day. The episodes of the series Mynou
// tracks sit on their air dates; the films in the library or asked for sit
// on the day they can be found, and on their cinema release when it is
// known. A month is a grid of weeks starting on Monday, in the address
// (#calendar/2026-12; #calendar is the month of today). On a phone, and on
// demand elsewhere, the month is an agenda of the days that have something.
//
// One read of GET /api/calendar/days covers the month's grid, six weeks at
// most; it is read again when the jobs changed, and at least every few
// minutes while the page is open. Dates are days: they read the same in
// every time zone, and today is the day here.

const SAVED = 'mynou.calendar';
const STALE = 300_000;
const FRESH = 10_500;
/** Titles a day of the grid shows before it says how many more there are. */
const SHOWN = 4;

const saved = (() => {
  try { return JSON.parse(localStorage.getItem(SAVED) ?? '{}') ?? {}; } catch { return {}; }
})();
const prefs = {
  kind: ['movie', 'series'].includes(saved.kind) ? saved.kind : '',
  layout: saved.layout === 'agenda' ? 'agenda' : 'month',
};
function remember() {
  try { localStorage.setItem(SAVED, JSON.stringify(prefs)); } catch { /* the choice lasts for this visit */ }
}

/** Answers by window, `from:to`: { value, error, at, sequence, reading }. */
const answers = new Map();
/** The day of the grid that holds the focus, and whether to move it there. */
const focus = { date: '', pending: false };
let painted = '';
/** Whether the days gone by of this month are unfolded in the agenda. */
let earlierOpen = false;

const phone = matchMedia('(max-width: 40rem)');
const pad = (n) => String(n).padStart(2, '0');
/** A local calendar day as YYYY-MM-DD. */
const dayOf = (date) => `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}`;
const today = () => dayOf(new Date());
/** The local date of a YYYY-MM-DD day, at noon so no clock change moves it. */
const dateOf = (day) => { const [y, m, d] = day.split('-').map(Number); return new Date(y, m - 1, d, 12); };
const addDays = (day, n) => { const date = dateOf(day); date.setDate(date.getDate() + n); return dayOf(date); };
const monthOf = (day) => day.slice(0, 7);
const addMonths = (month, n) => { const [y, m] = month.split('-').map(Number); return dayOf(new Date(y, m - 1 + n, 1, 12)).slice(0, 7); };

const monthName = new Intl.DateTimeFormat(undefined, { month: 'long', year: 'numeric' });
const monthOnly = new Intl.DateTimeFormat(undefined, { month: 'long' });
const longDay = new Intl.DateTimeFormat(undefined, { weekday: 'long', day: 'numeric', month: 'long' });
const shortWeekday = new Intl.DateTimeFormat(undefined, { weekday: 'short' });
const longWeekday = new Intl.DateTimeFormat(undefined, { weekday: 'long' });
const shortDate = new Intl.DateTimeFormat(undefined, { day: 'numeric', month: 'short' });
const count = (n) => Number(n).toLocaleString();
const plural = (n, one, many = `${one}s`) => `${count(n)} ${Number(n) === 1 ? one : many}`;

/** The month the address names, or today's. */
function shownMonth() {
  const param = currentParam();
  return /^[0-9]{4}-(0[1-9]|1[0-2])$/.test(param) && param >= '1801-01' && param <= '9998-12' ? param : monthOf(today());
}

/** The days of a month's grid: whole weeks from the Monday on or before its
    first day to the Sunday on or after its last. */
function gridOf(month) {
  const first = `${month}-01`;
  const from = addDays(first, -((dateOf(first).getDay() + 6) % 7));
  const last = addDays(`${addMonths(month, 1)}-01`, -1);
  const to = addDays(last, 6 - ((dateOf(last).getDay() + 6) % 7));
  const days = [];
  for (let day = from; day <= to; day = addDays(day, 1)) days.push(day);
  return { from, to, days };
}

// ------------------------------------------------------------- reading --

const sequence = () => data.get('jobs')?.data?.sequence ?? null;

/** Reads the window again when it was never read, is old, or the jobs changed since. */
function read(from, to) {
  const key = `${from}:${to}`;
  const known = answers.get(key);
  const age = known ? Date.now() - known.at : Infinity;
  if (known?.reading || (known && age < STALE && (known.sequence === sequence() || age < FRESH))) return known;
  const entry = known ?? { value: null, error: null, at: 0, sequence: null };
  entry.reading = true;
  answers.set(key, entry);
  const asked = sequence();
  link.call('GET', `/api/calendar/days?from=${from}&to=${to}`)
    .then((value) => { entry.value = value; entry.error = null; }, (error) => { entry.error = error.message || 'Unavailable'; })
    .finally(() => {
      entry.reading = false;
      entry.at = Date.now();
      entry.sequence = asked;
      if (currentView() === 'calendar') views.calendar.render();
    });
  return entry;
}

// -------------------------------------------------------------- entries --

const EPISODE_STATES = {
  library: ['In library', 'ok'],
  downloading: ['Downloading', 'accent'],
  wanted: ['Wanted', 'warn'],
  missing: ['Missing', 'bad'],
  upcoming: ['Not aired yet', ''],
};
const FILM_STATES = { ...EPISODE_STATES, upcoming: ['Not yet available', ''] };
/** What a film's day is: [short, long]. */
const FILM_DAYS = {
  digital: ['Digital', 'Digital release'],
  physical: ['Disc', 'Out on disc'],
  tv: ['On TV', 'First shown on TV'],
  theatrical: ['Expected', 'Expected out'],
  release: ['Expected', 'Expected out'],
};
// The most pressing state of a group shows first.
const URGENCY = ['missing', 'wanted', 'downloading', 'upcoming', 'library'];

const episodeTag = (season, from, to) => `S${pad(season)} E${pad(from)}${to > from ? `–E${pad(to)}` : ''}`;
/** "S06 E01–E10", "S01 E10, S02 E01": runs of numbers, season by season. */
function codeOf(episodes) {
  const parts = [];
  for (const e of episodes) {
    const last = parts.at(-1);
    if (last && last.season === e.season && e.episode === last.to + 1) last.to = e.episode;
    else parts.push({ season: e.season, from: e.episode, to: e.episode });
  }
  return parts.map((p) => episodeTag(p.season, p.from, p.to)).join(', ');
}

/** A day's entries as the page shows them: each film apart, the episodes of
    one series together. */
function groupsOf(items) {
  const groups = [];
  const series = new Map();
  for (const item of items) {
    if (item.kind === 'movie') {
      const [short, long] = item.event === 'cinema' ? ['Cinema', 'In cinemas'] : FILM_DAYS[item.basis] ?? ['Out', 'Out'];
      const [label, tone] = FILM_STATES[item.state] ?? FILM_STATES.upcoming;
      const notes = [long];
      if (item.event === 'cinema' && item.release_date) notes.push(`can be found from ${shortDate.format(dateOf(item.release_date))}`);
      if (item.event !== 'cinema' && item.cinema_date) notes.push(`in cinemas ${shortDate.format(dateOf(item.cinema_date))}`);
      groups.push({
        key: `movie:${item.tmdb_id}:${item.event}`, kind: 'movie', title: item.title ?? '', year: item.year, art: ['movie', item.tmdb_id],
        code: short, line: [notes.join(', '), Number(item.year) ? String(item.year) : null].filter(Boolean).join(' · '),
        state: item.state, label, tone, secondary: item.event === 'cinema', followed: true,
        href: titleHref('movie', item.tmdb_id) ?? '#library',
      });
      continue;
    }
    const id = item.tmdb_id ?? item.series_id;
    let group = series.get(id);
    if (!group) {
      group = { key: `series:${id}`, kind: 'series', title: item.title ?? '', episodes: [], art: ['series', item.tmdb_id] };
      series.set(id, group);
      groups.push(group);
    }
    group.episodes.push(item);
  }
  for (const group of groups.filter((g) => g.kind === 'series')) {
    const episodes = group.episodes.sort((a, b) => a.season - b.season || a.episode - b.episode);
    const states = new Map();
    for (const e of episodes) states.set(e.state, (states.get(e.state) ?? 0) + 1);
    group.state = URGENCY.find((s) => states.has(s)) ?? 'upcoming';
    // An episode no longer followed is only waited for when something seeks it.
    group.followed = episodes.some((e) => e.monitored !== false) || ['library', 'downloading', 'wanted'].includes(group.state);
    const [label, tone] = !group.followed ? ['Not followed', ''] : EPISODE_STATES[group.state];
    group.tone = tone;
    group.label = states.size > 1
      ? URGENCY.filter((s) => states.has(s)).map((s) => `${states.get(s)} ${EPISODE_STATES[s][0].toLowerCase()}`).join(' · ')
      : label;
    group.code = codeOf(episodes);
    group.line = episodes.length === 1
      ? [group.code, episodes[0].episode_title].filter(Boolean).join(' · ')
      : `${group.code} · ${plural(episodes.length, 'episode')}`;
    const first = episodes[0];
    group.href = titleHref('series', first.tmdb_id, first.season, first.episode) ?? '#library';
  }
  return groups;
}

/** One line of a day of the grid. */
function gridItem(group) {
  const said = [group.title, group.code, group.label].join(', ');
  return h('li', {},
    h('a', {
      class: 'cal-item', href: group.href, tabindex: '-1', title: [group.title, group.line, group.label].filter(Boolean).join(' · '),
      dataset: { kind: group.kind, state: group.state, tone: group.tone, followed: String(group.followed), secondary: String(Boolean(group.secondary)) },
      'aria-label': said,
    },
    h('span', { class: 'cal-mark', 'aria-hidden': 'true' }),
    h('span', { class: 'cal-name' }, group.title),
    h('span', { class: 'cal-code' }, group.code)));
}

/** A poster served by Mynou, asked for only once it nears the screen. */
function thumb(group) {
  const el = h('span', { class: 'thumb cal-thumb', 'aria-hidden': 'true', dataset: { tone: toneOf(group.title || 'Untitled', 8) } });
  const url = artUrl(...group.art);
  if (url) {
    const img = h('img', { class: 'thumb-art', alt: '', loading: 'lazy', decoding: 'async', src: url });
    img.addEventListener('error', () => { img.hidden = true; }, { once: true });
    el.append(img);
  }
  return el;
}

/** One title of the agenda: its poster, its name, what comes out, its state. */
function agendaItem(group) {
  return h('li', {},
    h('a', {
      class: 'cal-row', href: group.href,
      dataset: { kind: group.kind, state: group.state, tone: group.tone, followed: String(group.followed), secondary: String(Boolean(group.secondary)) },
    },
    thumb(group),
    h('span', { class: 'cal-row-text' },
      h('span', { class: 'cal-row-title' }, group.title),
      h('span', { class: 'cal-row-line' }, group.line)),
    // A day still to come says by itself that it has not come yet.
    group.state === 'upcoming' && group.followed && !group.secondary ? null
      : h('span', { class: 'cal-row-state', dataset: { tone: group.tone } }, group.label)));
}

// ------------------------------------------------------------- painting --

const kinds = (items) => items.filter((item) => !prefs.kind || (prefs.kind === 'movie') === (item.kind === 'movie'));

/** The entries of each day of the answer, filtered by kind. */
function byDay(answer) {
  const days = new Map();
  for (const item of kinds(answer?.items ?? [])) {
    if (!days.has(item.date)) days.set(item.date, []);
    days.get(item.date).push(item);
  }
  return days;
}

function dayName(day, now) {
  const words = longDay.format(dateOf(day));
  return day === now ? `Today, ${words}` : day === addDays(now, 1) ? `Tomorrow, ${words}` : words;
}

function paintGrid(body, month, grid, days, now, busyReading) {
  const cells = grid.days.map((day) => {
    const groups = groupsOf(days.get(day) ?? []);
    const outside = monthOf(day) !== month;
    const shown = groups.length > SHOWN ? groups.slice(0, SHOWN - 1) : groups;
    const more = groups.length - shown.length;
    const said = [dayName(day, now), outside ? monthOnly.format(dateOf(day)) : null,
      groups.length ? plural(groups.length, 'title') : 'nothing comes out'].filter(Boolean).join(', ');
    return h('td', {
      dataset: { date: day, today: String(day === now), outside: String(outside), past: String(day < now) },
      tabindex: '-1', 'aria-label': said,
    },
    h('span', { class: 'cal-num', 'aria-hidden': 'true' }, String(dateOf(day).getDate())),
    groups.length ? h('ul', { class: 'cal-items' }, shown.map(gridItem)) : null,
    more ? h('button', { type: 'button', class: 'cal-more', tabindex: '-1', dataset: { date: day } }, `${count(more)} more`) : null);
  });
  const weeks = [];
  for (let i = 0; i < cells.length; i += 7) weeks.push(h('tr', {}, cells.slice(i, i + 7)));
  const heads = grid.days.slice(0, 7).map((day) => h('th', { scope: 'col', 'aria-label': longWeekday.format(dateOf(day)) },
    h('span', { 'aria-hidden': 'true' }, shortWeekday.format(dateOf(day)))));
  const table = h('table', { class: 'cal-grid', role: 'grid', 'aria-labelledby': 'calendar-month', 'aria-describedby': 'calendar-keys', 'aria-busy': String(busyReading) },
    h('thead', {}, h('tr', {}, heads)), h('tbody', {}, weeks));
  // A grid drawn again while it holds the focus keeps it on the same day.
  const held = body.contains(document.activeElement);
  body.replaceChildren(table);
  // One day of the grid is in the tab order: the one last focused, else today, else the first.
  const wanted = [focus.date, now, `${month}-01`].find((day) => day && monthOf(day) === month && grid.days.includes(day));
  const cell = $(`td[data-date="${wanted}"]`, table);
  cell.tabIndex = 0;
  if (focus.pending || held) { focus.pending = false; cell.focus(); }
}

function agendaDay(day, list, now) {
  const date = dateOf(day);
  return h('li', { class: 'cal-day', dataset: { today: String(day === now), past: String(day < now) } },
    h('h3', { class: 'cal-day-head' },
      h('span', { class: 'cal-day-num' }, String(date.getDate())),
      h('span', { class: 'cal-day-words' },
        h('span', { class: 'cal-day-week' }, day === now ? 'Today' : day === addDays(now, 1) ? 'Tomorrow' : longWeekday.format(date)),
        h('span', { class: 'visually-hidden' }, ` ${longDay.format(date)}`))),
    list.length ? h('ul', { class: 'cal-rows' }, groupsOf(list).map(agendaItem)) : h('p', { class: 'cal-none' }, 'Nothing comes out today.'));
}

function paintAgenda(body, month, days, now) {
  const own = [...days.keys()].filter((day) => monthOf(day) === month).sort();
  const showToday = monthOf(now) === month;
  const listed = showToday && !own.includes(now) ? [...own, now].sort() : own;
  if (!listed.length) {
    body.replaceChildren(h('p', { class: 'empty cal-empty' }, emptyText(month)));
    return;
  }
  // In the month of today, the days gone by fold away above it.
  const earlier = showToday ? listed.filter((day) => day < now) : [];
  const ahead = listed.filter((day) => !earlier.includes(day));
  const list = (from) => h('ol', { class: 'cal-days' }, from.map((day) => agendaDay(day, days.get(day) ?? [], now)));
  const titles = earlier.reduce((n, day) => n + groupsOf(days.get(day)).length, 0);
  // A list drawn again keeps the focus on the title that had it.
  const focused = body.contains(document.activeElement) ? document.activeElement.getAttribute('href') : null;
  body.replaceChildren(...[
    earlier.length ? h('details', { class: 'cal-earlier', open: earlierOpen, ontoggle: (event) => { earlierOpen = event.target.open; } },
      h('summary', {}, icon('chevron'), `Earlier in ${monthOnly.format(dateOf(`${month}-01`))}`, h('span', { class: 'cal-earlier-count' }, plural(titles, 'title'))),
      list(earlier)) : null,
    list(ahead),
  ].filter(Boolean));
  if (focused) body.querySelector(`a[href="${CSS.escape(focused)}"]`)?.focus();
}

function emptyText(month) {
  const name = monthOnly.format(dateOf(`${month}-01`));
  if (prefs.kind === 'movie') return `No film of your library or of your requests comes out in ${name}.`;
  if (prefs.kind === 'series') return `No episode of the series you track airs in ${name}.`;
  return `Nothing of your library or of your requests comes out in ${name}.`;
}

function paintFoot(answer) {
  const foot = $('#calendar-foot');
  const legend = h('ul', { class: 'cal-legend', 'aria-label': 'What the marks say' },
    [['ok', 'In library'], ['accent', 'Downloading'], ['warn', 'Wanted'], ['bad', 'Missing'], ['', 'Not yet available'], ['', 'In cinemas', 'true']]
      .map(([tone, words, secondary = 'false']) => h('li', { dataset: { tone, secondary } }, h('span', { class: 'cal-mark', 'aria-hidden': 'true' }), words)));
  const undated = answer?.undated ?? {};
  const films = Number(undated.films) || 0;
  const series = Number(undated.series) || 0;
  const missing = [films ? plural(films, 'film') : null, series ? plural(series, 'series', 'series') : null].filter(Boolean);
  const notes = [];
  if (answer?.truncated && answer.until) notes.push(h('p', {}, `Too much comes out to show it all: the calendar stops after ${longDay.format(dateOf(answer.until))}.`));
  if (missing.length) {
    notes.push(h('p', {}, `Not on the calendar: ${missing.join(' and ')} of your library without dates. `,
      'Mynou learns a film’s release dates when it looks for it, and the air dates of a series when it tracks it.'));
  }
  foot.replaceChildren(legend, ...notes);
}

function paintTabs(answer, month) {
  const items = (answer?.items ?? []).filter((item) => monthOf(item.date) === month);
  const films = new Set(items.filter((i) => i.kind === 'movie').map((i) => `${i.tmdb_id}:${i.event}:${i.date}`)).size;
  const episodes = items.length - films;
  for (const button of $('#calendar-kinds').children) {
    const kind = button.dataset.kind;
    button.setAttribute('aria-pressed', String(kind === prefs.kind));
    const n = kind === 'movie' ? films : kind === 'series' ? episodes : items.length;
    button.querySelector('span').textContent = answer ? count(n) : '';
  }
}

function render() {
  const month = shownMonth();
  const now = today();
  const grid = gridOf(month);
  const entry = read(grid.from, grid.to);
  const layout = phone.matches ? 'agenda' : prefs.layout;
  const answer = entry.value?.from === grid.from ? entry.value : null;
  // The months on either side are read ahead, so a step shows at once.
  if (answer) for (const step of [-1, 1]) { const next = gridOf(addMonths(month, step)); read(next.from, next.to); }
  const view = $('#view-calendar');
  view.dataset.layout = layout;
  $('#calendar-month').textContent = monthName.format(dateOf(`${month}-01`));
  $('#calendar-prev').href = `#calendar/${addMonths(month, -1)}`;
  $('#calendar-next').href = `#calendar/${addMonths(month, 1)}`;
  for (const button of $('#view-calendar .view-toggle').children) button.setAttribute('aria-pressed', String(button.dataset.layout === layout));
  paintTabs(answer, month);
  const signature = JSON.stringify([month, now, layout, prefs.kind, answer ? entry.at : null, entry.error, entry.reading && !answer]);
  if (signature === painted && !focus.pending) return;
  painted = signature;
  const body = $('#calendar-body');
  if (entry.error && !answer) {
    body.replaceChildren(h('p', { class: 'empty' }, entry.error));
    paintFoot(null);
    return;
  }
  const days = byDay(answer);
  if (layout === 'agenda') {
    if (!answer) body.replaceChildren(h('p', { class: 'empty cal-empty', 'aria-busy': 'true' }, 'Loading…'));
    else paintAgenda(body, month, days, now);
  } else {
    paintGrid(body, month, grid, days, now, !answer);
  }
  paintFoot(answer);
}

// ------------------------------------------------------------ keyboard --

/** Moves the focus to `day`, in this month's grid or in the next one shown. */
function goTo(day) {
  focus.date = day;
  const cell = $(`#calendar-body td[data-date="${day}"]`);
  const month = shownMonth();
  if (cell && monthOf(day) === month) {
    for (const other of $('#calendar-body').querySelectorAll('td[tabindex="0"]')) other.tabIndex = -1;
    cell.tabIndex = 0;
    cell.focus();
    return;
  }
  focus.pending = true;
  location.hash = `#calendar/${monthOf(day)}`;
}

function onKey(event) {
  const cell = event.target.closest('td[data-date]');
  if (!cell || event.altKey || event.ctrlKey || event.metaKey) return;
  const day = cell.dataset.date;
  if (event.target !== cell) {
    // Within a day: up and down through its titles, Escape back to the day.
    const items = [...cell.querySelectorAll('.cal-item, .cal-more')];
    const at = items.indexOf(event.target);
    const step = { ArrowDown: 1, ArrowUp: -1 }[event.key];
    if (step) {
      event.preventDefault();
      (items[at + step] ?? (step < 0 ? cell : items[at])).focus();
    } else if (event.key === 'Escape') {
      event.preventDefault();
      cell.focus();
    }
    return;
  }
  const weekday = (dateOf(day).getDay() + 6) % 7;
  const moves = {
    ArrowLeft: () => addDays(day, -1), ArrowRight: () => addDays(day, 1),
    ArrowUp: () => addDays(day, -7), ArrowDown: () => addDays(day, 7),
    Home: () => addDays(day, -weekday), End: () => addDays(day, 6 - weekday),
    PageUp: () => sameDayIn(day, -1), PageDown: () => sameDayIn(day, 1),
  };
  if (moves[event.key]) {
    event.preventDefault();
    focus.date = day;
    goTo(moves[event.key]());
  } else if (event.key === 'Enter' || event.key === ' ') {
    const first = cell.querySelector('.cal-item, .cal-more');
    if (first) { event.preventDefault(); first.focus(); }
  }
}

/** The same day of another month, or that month's last day. */
function sameDayIn(day, months) {
  const month = addMonths(monthOf(day), months);
  const last = Number(addDays(`${addMonths(month, 1)}-01`, -1).slice(8));
  return `${month}-${pad(Math.min(Number(day.slice(8)), last))}`;
}

/** Every title of a day, when its square of the grid cannot hold them. */
function openDay(day) {
  const entry = answers.get(`${gridOf(shownMonth()).from}:${gridOf(shownMonth()).to}`);
  const list = byDay(entry?.value).get(day) ?? [];
  openDetail({ title: longDay.format(dateOf(day)), eyebrow: plural(groupsOf(list).length, 'title') },
    h('ul', { class: 'cal-rows cal-sheet' }, groupsOf(list).map(agendaItem)));
}

views.calendar = {
  init() {
    $('#calendar-kinds').addEventListener('click', (event) => {
      const button = event.target.closest('button');
      if (!button || button.dataset.kind === prefs.kind) return;
      prefs.kind = button.dataset.kind;
      remember();
      render();
    });
    $('#view-calendar .view-toggle').addEventListener('click', (event) => {
      const button = event.target.closest('button');
      if (!button || button.dataset.layout === prefs.layout) return;
      prefs.layout = button.dataset.layout;
      remember();
      render();
    });
    $('#calendar-today').addEventListener('click', () => {
      focus.date = today();
      const grid = !phone.matches && prefs.layout === 'month';
      focus.pending = grid;
      if (location.hash !== '#calendar') { location.hash = '#calendar'; return; }
      render();
      if (!grid) $('#calendar-body .cal-day[data-today="true"]')?.scrollIntoView({ block: 'start' });
    });
    const body = $('#calendar-body');
    body.addEventListener('keydown', onKey);
    body.addEventListener('focusin', (event) => {
      const cell = event.target.closest('td[data-date]');
      if (cell) focus.date = cell.dataset.date;
    });
    body.addEventListener('click', (event) => {
      const more = event.target.closest('.cal-more');
      if (more) openDay(more.dataset.date);
    });
    phone.addEventListener('change', () => { if (currentView() === 'calendar') render(); });
  },
  render,
  leave() { painted = ''; },
  page() { return $('#calendar-body'); },
};
