// The address of a title's page, for every view that links to one. A film
// opens at #library/movie/ID, a series at #library/series/ID, and an episode
// on its series' page, scrolled to it: #library/series/ID/s01e02. ID is the
// title's TMDB identity, or the key the library gives a title without one.
// This module imports nothing, so any view may use it.

const pad = (n) => String(n).padStart(2, '0');
const PAGE = { movie: 'movie', series: 'series', episode: 'series', season: 'series', file: 'file' };

/** The page of a film (`movie`), a series (`series`) or one of its episodes
    (`episode`, or `series` with a season and an episode). Null without an identity. */
export function titleHref(kind, id, season, episode) {
  const page = PAGE[kind];
  const key = String(id ?? '').trim();
  if (!page || !/^([1-9][0-9]{0,15}|t[0-9a-f]{16})$/.test(key)) return null;
  const base = `#library/${page}/${key}`;
  const s = Number(season);
  const e = Number(episode);
  return page === 'series' && Number.isInteger(s) && s >= 0 && Number.isInteger(e) && e > 0 ? `${base}/s${pad(s)}e${pad(e)}` : base;
}

/** The page of the title a job or request names, or null. */
export const requestHref = (request = {}) =>
  titleHref(request.kind, request.tmdb_id, request.kind === 'episode' ? request.season : undefined, request.episode);

/** What a library address names: `{ kind, id, season?, episode? }`, or null
    for the library itself. `param` is what follows `#library/`. */
export function parseTitle(param) {
  const match = /^(movie|series|file)\/([1-9][0-9]{0,15}|t[0-9a-f]{16})(?:\/s([0-9]{1,4})e([0-9]{1,5}))?$/.exec(String(param ?? ''));
  if (!match) return null;
  const [, kind, id, season, episode] = match;
  if (episode !== undefined && (kind !== 'series' || !Number(episode))) return null;
  return { kind, id, ...(episode !== undefined ? { season: Number(season), episode: Number(episode) } : {}) };
}

/** A title's poster, or with `wide` the still behind its page, served by Mynou
    from the catalog so the browser keeps it. Null without a TMDB identity. */
export function artUrl(kind, tmdbId, wide = false) {
  const id = Number(tmdbId);
  if (!Number.isSafeInteger(id) || id < 1 || !['movie', 'series'].includes(kind)) return null;
  return `/api/library/art/${kind}/${id}/${wide ? 'backdrop' : 'poster'}`;
}

const SOURCES = { remux: 'Remux', bluray: 'Blu-ray', 'web-dl': 'WEB-DL', webrip: 'WEBRip', hdtv: 'HDTV', dvd: 'DVD', cam: 'CAM' };
const CODECS = { h264: 'H.264', h265: 'HEVC', av1: 'AV1', vp9: 'VP9' };

/** "4K", "1080p", "720p" or "SD" for a height in lines; null when unknown. */
export function resolutionLabel(value) {
  const lines = Number(value);
  if (!lines) return null;
  return lines >= 2160 ? '4K' : lines >= 720 ? `${lines}p` : 'SD';
}

/** The quality of a title or of a version in a few tags: resolution, source and codec. */
export const qualityTags = (item = {}) =>
  [resolutionLabel(item.resolution), SOURCES[item.source] ?? item.source, CODECS[item.codec] ?? item.codec].filter(Boolean);
