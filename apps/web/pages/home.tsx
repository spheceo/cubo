import { useEffect, useMemo, useState } from 'react';
import { useQueries, useQuery } from '@tanstack/react-query';
import type { LibraryItem, MediaSummary } from '@cubo/core';
import { CatalogError } from '@/components/catalog-error';
import { ContinueWatchingRow } from '@/components/continue-watching';
import { useCore } from '@/components/core-provider';
import { FeaturedHero } from '@/components/featured-hero';
import { MediaRow } from '@/components/media-row';
import { MotionReveal } from '@/components/motion-reveal';
import { HeroSkeleton, MediaRowSkeleton } from '@/components/page-skeletons';
import { ReleaseHero } from '@/components/release-hero';
import { ServicesRow } from '@/components/services-row';
import { WatchLaterList } from '@/components/watch-later-list';
import { isFeaturedEligible } from '@/lib/featured-selection';
import { partialDetails } from '@/lib/partial-details';
import { preloadPlayer } from '@/lib/preload-player';
import { recommend, recommendationSeeds, titleKey } from '@/lib/recommendations';
import { useBrowseArtwork } from '@/lib/use-browse-artwork';
import { useContinueWatching } from '@/lib/use-continue-watching';
import { useFeaturedTitle } from '@/lib/use-featured-title';
import { tmdbQueries } from '@/lib/queries';
import { useDocumentTitle } from '@/lib/use-document-title';

const EMPTY_HISTORY: LibraryItem[] = [];

function useDiscovery(history: LibraryItem[], trending: MediaSummary[], today: string) {
  const seeds = useMemo(() => recommendationSeeds(history, Date.now()), [history]);
  const details = useQueries({
    queries: seeds.map(({ item }) => tmdbQueries.details(item.mediaType, item.mediaId)),
  });
  const lists = useQueries({
    queries: seeds.map(({ item }) => tmdbQueries.related(item.mediaType, item.mediaId)),
  });
  const sources = seeds.map((seed, index) => ({
    ...seed, details: details[index].data, related: lists[index].data,
  }));
  return { ...recommend(history, sources, trending, today), loading: lists.some((query) => query.isLoading) };
}

export function HomePage() {
  useDocumentTitle(null);
  const { connection, connectionChecked, library } = useCore();
  const movies = useQuery(tmdbQueries.trending('movie'));
  const shows = useQuery(tmdbQueries.trending('tv'));
  const artwork = useBrowseArtwork();
  const row = useContinueWatching(undefined, artwork.hasBackdrop);
  const discovery = useDiscovery(library?.history ?? EMPTY_HISTORY,
    [...(movies.data ?? []), ...(shows.data ?? [])], row.today);
  const [elapsed, setElapsed] = useState(false);
  useEffect(() => {
    // Don't hold a usable page hostage to one slow metadata lookup.
    const timer = window.setTimeout(() => setElapsed(true), 900);
    return () => window.clearTimeout(timer);
  }, []);
  useEffect(preloadPlayer, []);

  const releases = row.releases.filter(({ show }) => artwork.hasHero(show));
  const hasReleases = releases.length > 0;
  const checking = !connectionChecked || (!!connection && !library) || !row.settled || discovery.loading;
  const pending = !elapsed && checking;
  const eligible = (item: MediaSummary) => artwork.hasHero(item) && isFeaturedEligible(item, row.today);
  const candidates = discovery.picks.filter(eligible).slice(0, 5);
  const pool = candidates.length ? candidates : discovery.fallback.filter(eligible);
  // Only the visible hero may request details and prepare a preview.
  const selection = useFeaturedTitle(
    'home', hasReleases || pending || !pool.length ? null : pool, artwork.hasHero, row.today,
  );
  const seen = selection && library?.history.some((item) =>
    item.mediaType === selection.mediaType && item.mediaId === selection.id);
  const featuredTitle = !hasReleases && !seen ? selection : null;
  const personal = !!featuredTitle && discovery.picks.some((item) => titleKey(item) === titleKey(featuredTitle));
  const featured = useQuery({
    ...tmdbQueries.details(featuredTitle ? featuredTitle.mediaType : 'movie', featuredTitle ? featuredTitle.id : 0),
    enabled: !!featuredTitle,
    placeholderData: featuredTitle ? partialDetails(featuredTitle) : undefined,
  });

  // Filter before limiting or reserving a card for a particular row.
  const moviePosters = movies.data?.filter(artwork.hasPoster);
  const showPosters = shows.data?.filter(artwork.hasPoster);
  const because = discovery.rows.map(({ seed, titles }) => ({
    seed,
    titles: titles.filter((title) => artwork.hasPoster(title)
      && (!featuredTitle || titleKey(title) !== titleKey(featuredTitle))).slice(0, 12),
  })).find(({ titles }) => titles.length > 0);
  const displayed = new Set(because?.titles.map(titleKey));
  if (featuredTitle) displayed.add(titleKey(featuredTitle));
  const otherPicks = discovery.picks.filter((title) => artwork.hasPoster(title) && !displayed.has(titleKey(title)));
  if (movies.isError && shows.isError && !pool.length && !row.entries.length && !pending) {
    return <CatalogError message="Could not load the catalogue." />;
  }

  return (
    <div className="min-h-dvh bg-background text-white" id="top" onErrorCapture={artwork.onErrorCapture}>
      {hasReleases ? (
        <ReleaseHero releases={releases} now={row.now} />
      ) : featuredTitle && featured.data ? (
        <FeaturedHero key={titleKey(featuredTitle)} item={featured.data} backdropPath={featuredTitle.backdropPath}
          partial={featured.isPlaceholderData} home personalized={personal} />
      ) : pending || movies.isLoading || shows.isLoading || (selection === undefined && pool.length) ? (
        <HeroSkeleton home />
      ) : (
        <div className="h-24" />
      )}

      <div className="relative space-y-10 px-6 sm:px-10">
        <ContinueWatchingRow {...row} className="pt-2" schedule />
        {because ? (
          <MediaRow title={`Because you watched ${because.seed.title}`} items={because.titles} />
        ) : null}
        {otherPicks.length >= 4 && discovery.rows.length > 1 ? (
          <MediaRow title="Picked for you" items={otherPicks} />
        ) : null}
        <ServicesRow />
        <WatchLaterList items={(library?.watchLater ?? []).filter(artwork.hasPoster)} />
        {moviePosters?.length ? (
          <MotionReveal>
            <section id="movies" className="scroll-mt-24">
              <MediaRow title="Trending" items={moviePosters} />
            </section>
          </MotionReveal>
        ) : movies.isLoading ? <MediaRowSkeleton /> : null}
        {showPosters?.length ? (
          <MotionReveal>
            <section id="series" className="scroll-mt-24">
              <MediaRow title="Binge-Worthy TV" items={showPosters} />
            </section>
          </MotionReveal>
        ) : shows.isLoading ? <MediaRowSkeleton /> : null}
      </div>
    </div>
  );
}
