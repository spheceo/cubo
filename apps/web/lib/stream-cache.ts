/**
 * The last source list seen for each title, kept in localStorage. Playback
 * normally waits on Torrentio for sources; when it is slow or down, the
 * saved list starts the race instead. Stale entries are harmless — the race
 * drops dead sources in seconds and the fresh list replaces the saved one.
 */
import type { MediaType, Stream } from '@cubo/core';
import { queryClient, streamQueries } from './queries';
import { isAccessibilityRelease } from './stream-select';

const STORAGE_KEY = 'cubo.streams.v1';
const MAX_TITLES = 60;
// Source lists can contain hundreds of releases, each with long tracker
// URLs. Keep synchronous reads small and leave room for playback progress,
// caption timings and preferences in the same origin's storage.
const MAX_CACHE_CHARS = 512 * 1024;
const MAX_LIST_CHARS = 64 * 1024;
/** How long a fresh lookup gets before the saved list is used instead. */
export const SLOW_LOOKUP_MS = 2_500;

type Saved = Record<string, { at: number; streams: Stream[] }>;

function storageKey(mediaType: MediaType, imdbId: string, season?: number, episode?: number) {
  return [mediaType, imdbId, season ?? '-', episode ?? '-'].join(':');
}

function readAll(): Saved {
  try {
    const parsed = JSON.parse(localStorage.getItem(STORAGE_KEY) ?? '{}') as unknown;
    return parsed && typeof parsed === 'object' && !Array.isArray(parsed) ? (parsed as Saved) : {};
  } catch {
    return {};
  }
}

export function loadStreams(key: string): Stream[] | null {
  const entry = readAll()[key];
  return Array.isArray(entry?.streams) && entry.streams.length > 0 ? entry.streams : null;
}

export function saveStreams(key: string, streams: Stream[]): void {
  if (streams.length === 0) return;
  try {
    // Only the offline fallback is bounded. The live race and manual
    // source list can still use every candidate from the provider.
    const fallback: Stream[] = [];
    let remaining = MAX_LIST_CHARS;
    for (const stream of streams) {
      const cost = JSON.stringify(stream).length + 1;
      if (cost > MAX_LIST_CHARS) continue;
      if (cost > remaining) break;
      remaining -= cost;
      fallback.push(stream);
    }
    if (!fallback.length) return;
    const saved = readAll();
    delete saved[key];
    saved[key] = { at: Date.now(), streams: fallback };
    let entries = Object.entries(saved)
      .filter(([, entry]) => Number.isFinite(entry?.at) && Array.isArray(entry?.streams))
      .sort(([, a], [, b]) => a.at - b.at)
      .slice(-MAX_TITLES);
    // A previous version may already have filled the quota. Shrink the
    // oldest half and retry instead of silently freezing the cache forever.
    while (entries.length) {
      const value = JSON.stringify(Object.fromEntries(entries));
      if (value.length <= MAX_CACHE_CHARS) {
        try {
          localStorage.setItem(STORAGE_KEY, value);
          return;
        } catch {
          // The remaining origin quota can be smaller than our budget.
        }
      }
      entries = entries.slice(Math.ceil(entries.length / 2));
    }
  } catch {
    // Quota or private mode: playback still works from the network.
  }
}

/** Fresh sources, or the saved list when the lookup fails, comes back
 *  empty, or takes longer than `SLOW_LOOKUP_MS`. */
export function fetchStreams(
  mediaType: MediaType,
  imdbId: string,
  season?: number,
  episode?: number,
): Promise<Stream[]> {
  const key = storageKey(mediaType, imdbId, season, episode);
  const fresh = queryClient
    .fetchQuery(streamQueries.streams(mediaType, imdbId, season, episode))
    .then((found) => {
      const streams = found.filter((stream) => !isAccessibilityRelease(stream));
      saveStreams(key, streams);
      return streams;
    });
  // Lists saved before this filter existed may still carry them.
  const saved = loadStreams(key)?.filter((stream) => !isAccessibilityRelease(stream));
  if (!saved?.length) return fresh.catch(() => [] as Stream[]);
  return Promise.race([
    fresh.then((streams) => (streams.length > 0 ? streams : saved)).catch(() => saved),
    new Promise<Stream[]>((resolve) => window.setTimeout(() => resolve(saved), SLOW_LOOKUP_MS)),
  ]);
}
