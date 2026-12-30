import type { DiscoverQuery, MediaType, SubtitleReleaseHint } from '@cubo/core';
import { QueryClient, queryOptions } from '@tanstack/react-query';
import { catalog, onStaleAnswer } from './api';
import { STALE_REFETCH_MS, staleQueryKey } from './stale-answers';

const TITLE_HREF_RE = /^\/(movie|tv)\/(\d+)(?:\/)?$/;

/** Shared client: TMDB data barely changes minute to minute, so revisits and
 *  back-navigation render instantly from cache instead of refetching. */
export const queryClient = new QueryClient({
  defaultOptions: {
    queries: {
      staleTime: 5 * 60 * 1000,
      gcTime: 30 * 60 * 1000,
      retry: 1,
      refetchOnWindowFocus: false,
    },
  },
});

onStaleAnswer((path) => {
  const queryKey = staleQueryKey(path);
  if (!queryKey) return;
  globalThis.setTimeout(() => {
    // Update a title page in place. Elsewhere (Home's hero, the player) the
    // new answer waits for the next visit instead of changing under the viewer.
    const inPlace = TITLE_HREF_RE.test(window.location.pathname);
    void queryClient.invalidateQueries({ queryKey, refetchType: inPlace ? 'active' : 'none' });
  }, STALE_REFETCH_MS);
});

export const tmdbQueries = {
  trending: (mediaType: MediaType) =>
    queryOptions({
      queryKey: ['tmdb', 'trending', mediaType],
      queryFn: () => catalog.tmdb.trending(mediaType),
    }),
  collection: (mediaType: MediaType, collection: 'popular' | 'top_rated' | 'current') =>
    queryOptions({
      queryKey: ['tmdb', 'collection', mediaType, collection],
      queryFn: () => catalog.tmdb.collection(mediaType, collection),
    }),
  /** One page of TMDB discover (service pages). */
  discoverPage: (query: DiscoverQuery) =>
    queryOptions({
      queryKey: ['tmdb', 'discover', 'page', { ...query, page: query.page ?? 1 }],
      queryFn: () => catalog.tmdb.discover({ ...query, page: query.page ?? 1 }),
    }),
  /** Which services operate where changes rarely; a day is plenty fresh. */
  providers: () =>
    queryOptions({
      queryKey: ['tmdb', 'providers'],
      queryFn: () => catalog.tmdb.providers(),
      staleTime: 24 * 60 * 60 * 1000,
      gcTime: 24 * 60 * 60 * 1000,
    }),
  providerRegions: () =>
    queryOptions({
      queryKey: ['tmdb', 'provider-regions'],
      queryFn: () => catalog.tmdb.providerRegions(),
      staleTime: 24 * 60 * 60 * 1000,
      gcTime: 24 * 60 * 60 * 1000,
    }),
  details: (mediaType: MediaType, id: number) =>
    queryOptions({
      queryKey: ['tmdb', 'details', mediaType, id],
      queryFn: () => catalog.tmdb.details(mediaType, id),
    }),
  related: (mediaType: MediaType, id: number) =>
    queryOptions({
      queryKey: ['tmdb', 'related', mediaType, id],
      queryFn: () => catalog.tmdb.related(mediaType, id),
      staleTime: 60 * 60 * 1000,
      retry: false,
    }),
  season: (showId: number, seasonNumber: number) =>
    queryOptions({
      queryKey: ['tmdb', 'season', showId, seasonNumber],
      queryFn: () => catalog.tmdb.season(showId, seasonNumber),
    }),
  search: (query: string) =>
    queryOptions({
      queryKey: ['tmdb', 'search', query],
      queryFn: () => catalog.tmdb.search(query),
    }),
};

export const streamQueries = {
  streams: (mediaType: MediaType, imdbId: string, season?: number, episode?: number) =>
    queryOptions({
      queryKey: ['streams', mediaType, imdbId, season ?? null, episode ?? null],
      queryFn: () => catalog.streams.get(mediaType, imdbId, season, episode),
      staleTime: 2 * 60 * 1000,
      // Keep a forthcoming episode through the handoff, not every large
      // source list browsed in the last half-hour.
      gcTime: 5 * 60 * 1000,
    }),
  subtitles: (
    mediaType: MediaType,
    imdbId: string,
    season?: number,
    episode?: number,
    release?: SubtitleReleaseHint | null,
  ) =>
    queryOptions({
      queryKey: [
        'subtitles',
        mediaType,
        imdbId,
        season ?? null,
        episode ?? null,
        release ?? null,
      ],
      // The first fetch (no hint) matches by title ID alone; once Core has
      // computed the OpenSubtitles hash of the playing file, the refetch
      // machine-matches the exact release and replaces badly-synced tracks.
      queryFn: () => catalog.subtitles.get(mediaType, imdbId, season, episode, release),
      staleTime: 30 * 60 * 1000,
      gcTime: 5 * 60 * 1000,
    }),
};

/** Warms the details cache for a `/movie/:id` or `/tv/:id` href so the title
 *  page renders instantly after the click. Safe no-op for other hrefs. */
export function prefetchHref(href: string): void {
  const match = TITLE_HREF_RE.exec(href);
  if (!match) return;
  const mediaType = match[1] as MediaType;
  const id = Number(match[2]);
  void queryClient
    .fetchQuery(tmdbQueries.details(mediaType, id))
    .then((details) => {
      if (!details.imdbId) return;
      if (mediaType === 'movie') {
        void queryClient.prefetchQuery(streamQueries.streams('movie', details.imdbId));
        return;
      }
      const firstSeason = details.seasons[0]?.seasonNumber ?? 1;
      void queryClient.prefetchQuery(tmdbQueries.season(id, firstSeason));
      void queryClient.prefetchQuery(
        streamQueries.streams('tv', details.imdbId, firstSeason, 1),
      );
    })
    .catch(() => undefined);
}
