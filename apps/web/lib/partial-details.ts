/**
 * A title's page and the Home hero need its full details, but the card that
 * led there already carried the name, artwork, rating and synopsis. Showing
 * those at once, and the rest when it arrives, beats a skeleton: nothing on
 * screen has to change place, it only gets filled in.
 */
import type { MediaDetails, MediaSummary, MediaType } from '@cubo/core';
import type { QueryClient } from '@tanstack/react-query';

export function partialDetails(summary: MediaSummary): MediaDetails {
  return {
    ...summary,
    imdbId: null,
    originalLanguage: null,
    logoPath: null,
    genres: [],
    runtime: null,
    numberOfSeasons: null,
    seasons: [],
    nextEpisode: null,
    lastEpisode: null,
    status: null,
  };
}

const isSummary = (value: unknown): value is MediaSummary =>
  typeof value === 'object' && value !== null
  && 'mediaType' in value && 'id' in value && 'backdropPath' in value && 'overview' in value;

/** What any list loaded so far (rows, catalog pages, search) knows about a
 *  title, or undefined if it was reached some other way. */
export function partialDetailsFromLists(
  client: QueryClient,
  mediaType: MediaType,
  id: number,
): MediaDetails | undefined {
  for (const [, data] of client.getQueriesData({ queryKey: ['tmdb'] })) {
    const list: unknown[] = Array.isArray(data)
      ? data
      : data && typeof data === 'object' && 'results' in data && Array.isArray(data.results)
        ? data.results
        : [];
    const found = list.find(
      (item): item is MediaSummary => isSummary(item) && item.mediaType === mediaType && item.id === id,
    );
    if (found) return partialDetails(found);
  }
  return undefined;
}
