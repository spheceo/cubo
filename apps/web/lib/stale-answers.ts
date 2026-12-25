/** Core has the next answer within a second or so of serving an old one. */
export const STALE_REFETCH_MS = 2_000;
/** When a service is down the refetch is old as well; do not keep asking. */
const ONCE_PER_MS = 5 * 60 * 1000;

const lastRefetch = new Map<string, number>();

/** The query to ask again for an answer Core marked as old, or null. Only a
 *  title's own facts (a new episode, its air date) are worth updating under
 *  the viewer; lists would reshuffle and wait for the next visit. */
export function staleQueryKey(path: string, now = Date.now()): (string | number)[] | null {
  const season = /^\/api\/tmdb\/tv\/(\d+)\/season\/(\d+)(?:\?|$)/.exec(path);
  const title = /^\/api\/tmdb\/(movie|tv)\/(\d+)(?:\?|$)/.exec(path);
  const key = season
    ? ['tmdb', 'season', Number(season[1]), Number(season[2])]
    : title
      ? ['tmdb', 'details', title[1], Number(title[2])]
      : null;
  if (!key || now - (lastRefetch.get(path) ?? -Infinity) < ONCE_PER_MS) return null;
  lastRefetch.set(path, now);
  return key;
}
