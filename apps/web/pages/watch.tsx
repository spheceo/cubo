import type { MediaType } from '@cubo/core';
import { useQuery } from '@tanstack/react-query';
import { useRef } from 'react';
import { useParams, useSearchParams } from 'react-router';
import { CatalogError } from '@/components/catalog-error';
import { playerModule } from '@/lib/preload-player';
import { useTodaySuccessor } from '@/lib/use-ready-episodes';
import { tmdbQueries } from '@/lib/queries';
import { useDocumentTitle } from '@/lib/use-document-title';
import { NotFoundPage } from './not-found';

function parseMediaType(value: string | undefined): MediaType | null {
  return value === 'movie' || value === 'tv' ? value : null;
}

export function WatchPage() {
  const fullscreenTargetRef = useRef<HTMLDivElement>(null);
  const params = useParams();
  const [searchParams] = useSearchParams();
  const mediaType = parseMediaType(params.mediaType);
  const id = Number(params.id);
  const valid = mediaType !== null && Number.isFinite(id);
  const player = useQuery({ ...playerModule, enabled: valid });

  const details = useQuery({
    ...tmdbQueries.details(mediaType ?? 'movie', id),
    enabled: valid,
  });

  const resolvedSeason =
    mediaType === 'tv'
      ? Number(searchParams.get('season')) || details.data?.seasons[0]?.seasonNumber || 1
      : undefined;
  const resolvedEpisode =
    mediaType === 'tv' ? Number(searchParams.get('episode')) || 1 : undefined;

  const season = useQuery({
    ...tmdbQueries.season(id, resolvedSeason ?? 1),
    // Beside the details, not after them, when the address names the season.
    enabled:
      valid && mediaType === 'tv' && (searchParams.has('season') || details.data != null),
  });

  const todaySuccessor = useTodaySuccessor(details.data, season.data, resolvedSeason, resolvedEpisode);

  useDocumentTitle(details.data ? `Watch ${details.data.title}` : 'Watch');

  if (!valid || details.error) return <NotFoundPage />;
  if (player.error) return <CatalogError message="The player could not be loaded." />;
  if (!details.data || !mediaType || !player.data) {
    return <div className="fixed inset-0 bg-black" aria-label="Loading player" />;
  }

  const { WatchScreen } = player.data;
  const currentEpisode =
    mediaType === 'tv'
      ? season.data?.find((entry) => entry.episodeNumber === resolvedEpisode)
      : undefined;
  const subtitle =
    mediaType === 'tv' && resolvedSeason != null && resolvedEpisode != null
      ? `S${resolvedSeason} E${resolvedEpisode}${currentEpisode?.name ? ` · ${currentEpisode.name}` : ''}`
      : details.data.releaseDate.slice(0, 4) || null;

  return (
    <div ref={fullscreenTargetRef} className="fixed inset-0 bg-black">
      <WatchScreen
        key={`${mediaType}:${id}:${resolvedSeason ?? '-'}:${resolvedEpisode ?? '-'}`}
        fullscreenTargetRef={fullscreenTargetRef}
        mediaType={mediaType}
        mediaId={id}
        imdbId={details.data.imdbId}
        title={details.data.title}
        subtitle={subtitle}
        backHref={`/${mediaType}/${id}`}
        backdropPath={details.data.backdropPath}
        posterPath={details.data.posterPath}
        logoPath={details.data.logoPath}
        originalLanguage={details.data.originalLanguage}
        season={resolvedSeason}
        episode={resolvedEpisode}
        seasons={details.data.seasons}
        todaySuccessor={todaySuccessor}
      />
    </div>
  );
}
