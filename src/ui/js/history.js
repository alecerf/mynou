import { label, jobLabel, dateTime, relativeTime, episodeCode, qualityOf, JOB_ICONS, jobTone } from './format.js';
import { h, icon } from './dom.js';
import { quality } from './components.js';
import { openJob } from './jobs.js';

// Where a title came from: the jobs Mynou ran for it, newest first, each
// opening on its own sheet with its steps. A page shows this list in its
// "History" section; it takes the jobs as the service sends them, so a later,
// richer history can take its place without touching the page around it.

/** Who or what asked for a job, in a few words. */
function origin(job) {
  if (job.upgrade_parent) return 'Upgrade';
  if (job.irc_origin) return 'Announced on IRC';
  if (job.pack_file || job.pack_origin) return 'From a season pack';
  if (job.requester) return 'Requested by a requester';
  if (job.request?.source_path) return 'Added from a file';
  if (job.request?.source_url) return 'Added from a link';
  return 'Requested';
}

/** One job of a title's history. */
function entry(job, episodes) {
  const request = job.request ?? {};
  const tone = job.state === 'ready' ? 'ok' : jobTone(job.state);
  const what = [episodes && request.kind === 'episode' ? episodeCode(request) : null, origin(job)].filter(Boolean).join(' · ');
  const note = job.last_error && job.state !== 'ready' ? job.last_error : job.release?.title ?? '';
  return h('li', { class: 'row history-entry' },
    h('span', { class: 'row-state', dataset: { tone } }, icon(JOB_ICONS[job.state] ?? 'clock')),
    h('button', { type: 'button', class: 'open', onclick: () => openJob(job) },
      h('span', { class: 'title' }, what, h('span', { class: 'badge', dataset: { tone } }, job.state === 'wanted' ? jobLabel(job) : label('job', job.state))),
      note ? h('span', { class: 'sub', dataset: { tone: job.state === 'failed' ? 'bad' : '' } }, note) : null),
    quality(qualityOf(job.release?.title).slice(0, 2)),
    h('time', { class: 'row-time', title: dateTime(job.created_at) }, relativeTime(job.created_at)));
}

/** The history of a film or of an episode: `jobs` as the service lists them.
    With `episodes`, each line names its episode. */
export function titleHistory(jobs, { episodes = false, empty = 'Nothing recorded yet.' } = {}) {
  const list = Array.isArray(jobs) ? jobs : [];
  if (!list.length) return h('p', { class: 'muted history-empty' }, empty);
  return h('ol', { class: 'activity-list history-list' }, list.map((job) => entry(job, episodes)));
}
