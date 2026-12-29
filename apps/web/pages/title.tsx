import type { MediaType } from '@cubo/core';
import { useQuery } from '@tanstack/react-query';
import { useEffect } from 'react';
import { useParams } from 'react-router';
import { CatalogError } from '@/components/catalog-error';
import { TitleSkeleton } from '@/components/page-skeletons';
import { useCore } from '@/components/core-provider';
import { TitleDetail } from '@/components/title-detail';
import { completedNearEnd, latestHistoryForTitle } from '@/lib/library';
import { partialDetailsFromLists } from '@/lib/partial-details';
import { preloadPlayer } from '@/lib/preload-player';
import { queryClient, tmdbQueries } from '@/lib/queries';
import { useDocumentTitle } from '@/lib/use-document-title';
import { NotFoundPage } from './not-found';

export function TitlePage({ mediaType }: { mediaType: MediaType }) {
  const { id: rawId } = useParams();
  const id = Number(rawId);
  const valid = Number.isFinite(id);

  const { library } = useCore();
  const resume = latestHistoryForTitle(library?.history, mediaType, id);
  const details = useQuery({
    ...tmdbQueries.details(mediaType, id),
    enabled: valid,
    // After a finished episode, Play means the next one, and only the full
    // details know which that is.
    placeholderData: () =>
      resume && mediaType === 'tv' && completedNearEnd(resume)
        ? undefined
        : partialDetailsFromLists(queryClient, mediaType, id),
  });
  const seasonNumber = resume?.season ?? details.data?.seasons[0]?.seasonNumber ?? 1;
  const episodes = useQuery({
    ...tmdbQueries.season(id, seasonNumber),
    // Beside the details, not after them: nearly every show starts at season
    // 1, and one the viewer is watching has its season in the library.
    enabled: valid && mediaType === 'tv',
  });

  useDocumentTitle(details.data?.title ?? null);
  useEffect(preloadPlayer, []);

  if (!valid) return <NotFoundPage />;
  if (details.error) {
    const message = details.error instanceof Error ? details.error.message : '';
    if (message.includes('TMDB_API_KEY')) return <CatalogError message={message} />;
    return <NotFoundPage />;
  }
  if (!details.data) return <TitleSkeleton />;

  return <TitleDetail details={details.data} episodes={episodes.data ?? []} partial={details.isPlaceholderData} />;
}
