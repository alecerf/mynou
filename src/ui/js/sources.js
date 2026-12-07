import { sentence } from './format.js';
import { data, itemsOf } from './store.js';
import { link } from './link.js';

// Indexer, IRC and Plex problems, shared by the overview and the settings.

// Codes of an indexer's last error, and of a feed's last poll.
export const INDEXER_ERRORS = {
  authentication_rejected: 'The key or login was refused', rate_limited: 'Too many searches; waiting', response_rejected: 'The indexer answered with an error',
  source_unavailable: 'The indexer is unavailable for now',
  parse_rejected: 'The answer could not be read', request_failed: 'Could not be reached', protection_unavailable: 'Its network protection is not ready',
  policy_changed: 'Its settings changed', disabled: 'Turned off',
  origin_rejected: 'A request to another address was refused',
  authentication_failed: 'The key or login was refused', network_failed: 'Could not be reached', timed_out: 'Took too long to answer',
  storage_failed: 'What it listed could not be saved', capture_rejected: 'What it listed could not be saved', unsupported_format: 'Its kind cannot be read',
};
// Why a request could not reach the indexer, from the cause of its last network failure.
const NETWORK_CAUSES = {
  deadline: 'no answer in time', dns: 'address not found', unreachable: 'server unreachable', reset: 'connection dropped', closed: 'connection dropped',
  aborted: 'connection dropped', tls: 'secure connection failed', tls_alert: 'secure connection failed', tls_certificate: 'certificate refused',
  tls_truncated: 'secure connection failed', redirect_refused: 'redirect refused', redirect_limit: 'too many redirects',
};
// Feed outcomes that are no failure.
const QUIET_FEED = new Set(['ok', 'busy', 'disabled', 'downloads_off']);
// Failures in a row after which an indexer is failing rather than degraded.
const FAILING_STREAK = 3;

export const plexError = (text) => String(text).replace(/^Plex:\s*/, '');
export const indexerReports = () => data.get('indexers')?.data?.sources ?? [];
export const feedReports = () => data.get('feeds')?.data?.sources ?? [];
export const ircReports = () => data.get('irc')?.data?.sources ?? [];
const seconds = (value) => Number(value) || 0;

/** The last success of an indexer, its searches or its feed, in Unix seconds; 0 if none. */
export const lastSuccess = (report, feed) => Math.max(seconds(report?.last_success_at), seconds(feed?.last_success_at));

/** An error code in plain words, with what a network failure or an HTTP answer adds. */
export function indexerError(code, report) {
  const text = INDEXER_ERRORS[code] ?? sentence(code);
  const failure = report?.last_failure;
  if ((code === 'request_failed' || code === 'network_failed') && NETWORK_CAUSES[failure?.cause]
    && seconds(failure.at) >= seconds(report.last_success_at)) return `${text}: ${NETWORK_CAUSES[failure.cause]}`;
  if (code === 'response_rejected' && report?.last_status) return `${text} (HTTP ${report.last_status})`;
  return text;
}

/** The health of one indexer, from its live report and the report of its feed:
    `ok`, `degraded`, `failing`, `off` or `idle` (never asked yet), a tone and
    words. A request refused by Mynou's own pacing is no problem; a cooldown the
    indexer asked for is. */
export function indexerHealth(report, feed = null) {
  if (!report) return { state: 'idle', tone: '', text: 'No reading yet' };
  if (report.enabled === false) return { state: 'off', tone: '', text: report.last_action === 'pause' ? 'Paused' : 'Off' };
  const streak = Math.max(seconds(report.consecutive_failures), seconds(feed?.consecutive_failures));
  const cooldown = Math.max(seconds(report.cooldown_secs), seconds(feed?.cooldown_secs));
  const error = report.last_error && report.last_error !== 'disabled' ? report.last_error : null;
  const feedError = feed?.last_outcome && !QUIET_FEED.has(feed.last_outcome) ? feed.last_outcome : null;
  // A search or a feed that failed last; pacing alone, with nothing failed, is not counted.
  const code = (error === 'rate_limited' && !cooldown && !streak ? null : error) ?? feedError;
  const worked = lastSuccess(report, feed) > 0 || seconds(report.successes) > 0;
  const base = { streak, cooldown, code };
  if (cooldown || code === 'rate_limited') return { ...base, state: 'degraded', tone: 'warn', text: INDEXER_ERRORS.rate_limited };
  if (code) {
    const failing = streak >= FAILING_STREAK || !worked || /^authentication_/.test(code);
    return { ...base, state: failing ? 'failing' : 'degraded', tone: failing ? 'bad' : 'warn', text: indexerError(code, report) };
  }
  if (report.protection === 'protected' && report.protection_ready === false) return { ...base, state: 'degraded', tone: 'warn', text: 'Waiting for the VPN' };
  return worked ? { ...base, state: 'ok', tone: 'ok', text: 'Working' } : { ...base, state: 'idle', tone: '', text: 'Not used yet' };
}

/** Each indexer the service runs, with its feed and its health. */
export function indexerStates() {
  const feeds = new Map(feedReports().map((feed) => [feed.id, feed]));
  return indexerReports().map((report) => {
    const feed = feeds.get(report.id) ?? null;
    return { report, feed, health: indexerHealth(report, feed) };
  });
}

/** Indexer and IRC problems, for the overview. */
export function sourceProblems() {
  const indexers = indexerStates().filter(({ health }) => health.state === 'failing' || health.state === 'degraded')
    .map(({ report, health }) => `Indexer ${report.name ?? report.id}: ${health.text}`);
  const irc = ircReports().filter((r) => r.health?.reason ?? r.health?.last_error)
    .map((r) => `IRC ${r.id}: ${r.health.reason ?? sentence(r.health.last_error)}`);
  return [...indexers, ...irc];
}

// Cross-seed discovery is not pushed: its report is read on demand, at most
// once per discovery pass, and kept with the pushed topics for every view.
const CROSS_SEED_STALE_MS = 60_000;
const CROSS_SEED_QUIET = new Set(['ok', 'not_due', 'disabled', 'pending', 'stopped']);
const CROSS_SEED_RESULTS = {
  layout_mismatch: 'files laid out differently', size_mismatch: 'sizes differ', already_present: 'already here', path_taken: 'folder taken',
  metainfo_unavailable: 'torrent unavailable', unsupported_metadata: 'unsupported torrent', registration_refused: 'refused by the client',
  needs_cross_seed_folder: 'needs a cross-seed folder', other_disk: 'on another disk', source_paused: 'source paused', files_in_place: 'files in place',
};
let crossSeedReading = null;
export const crossSeedReport = () => data.get('cross-seed')?.data ?? null;
/** Reads the cross-seed report again once the copy is a pass old: the read, or
    null when none starts. It resolves to whether a new report came. */
export function refreshCrossSeed() {
  const entry = data.get('cross-seed');
  if (crossSeedReading || (entry && Date.now() - entry.at < CROSS_SEED_STALE_MS)) return null;
  crossSeedReading = link.call('GET', '/api/cross-seed/discovery')
    .then((body) => { data.set('cross-seed', { status: 200, data: body, at: Date.now() }); return true; })
    // Unavailable for now: the last copy stays, and the next pass is read again.
    .catch(() => { data.set('cross-seed', { status: 503, data: entry?.data ?? null, at: Date.now() }); return false; })
    .finally(() => { crossSeedReading = null; });
  return crossSeedReading;
}
/** A cross-seed result or a search or feed state in plain words. */
export const crossSeedWords = (code) => CROSS_SEED_RESULTS[code] ?? (INDEXER_ERRORS[code] ?? sentence(code)).replace(/^\p{Lu}(?!\p{Lu})/u, (c) => c.toLowerCase());

/** What cross-seed discovery does with one indexer: its modes, its last pass, and
    what the recent outcomes kept in the report say about it. */
export function crossSeedOf(report, id) {
  if (!report || !id) return null;
  const mode = itemsOf(report.indexers).find((row) => row.id === id) ?? null;
  const pass = itemsOf(report.last_pass?.indexers).find((row) => row.id === id) ?? null;
  const added = itemsOf(report.added).filter((row) => row.indexer === id);
  const recent = itemsOf(report.recent).filter((row) => row.indexer === id);
  const refused = {};
  for (const row of recent) if (row.result === 'rejected') refused[row.reason] = (refused[row.reason] ?? 0) + 1;
  // A search or feed read that failed in the last pass.
  const failed = [['search', pass?.search], ['feed', pass?.feed]].filter(([, code]) => code && !CROSS_SEED_QUIET.has(code));
  return {
    running: report.enabled !== false, mode, pass, failed, refused,
    added: added.length, lastAdded: Math.max(0, ...added.map((row) => Number(row.at) || 0)), addedWindow: itemsOf(report.added).length,
    checked: recent.length, recentWindow: itemsOf(report.recent).length,
  };
}
