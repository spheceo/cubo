import { useEffect } from 'react';
import { useQuery } from '@tanstack/react-query';
import { CatalogError } from '@/components/catalog-error';
import { ContinueWatching, useContinueWatching } from '@/components/continue-watching';
import { useCore } from '@/components/core-provider';
import { EpisodeStripHero } from '@/components/episode-strip-hero';
import { FeaturedHero } from '@/components/featured-hero';
import { MediaRow } from '@/components/media-row';
import { MotionReveal } from '@/components/motion-reveal';
import { HeroSkeleton, MediaRowsSkeleton } from '@/components/page-skeletons';
import { ServicesRow } from '@/components/services-row';
import { WatchLaterList } from '@/components/watch-later-list';
import { heroEntry } from '@/lib/library';
import { partialDetails } from '@/lib/partial-details';
import { preloadPlayer } from '@/lib/preload-player';
import { warmPreviewClip } from '@/lib/preview-clip';
import { useFeaturedTitle } from '@/lib/use-featured-title';
import { tmdbQueries } from '@/lib/queries';
import { useDocumentTitle } from '@/lib/use-document-title';

export function HomePage() {
  useDocumentTitle(null);
  const { connection, connectionChecked, library } = useCore();

  const movies = useQuery(tmdbQueries.trending('movie'));
  const shows = useQuery(tmdbQueries.trending('tv'));
  const featuredTitle = useFeaturedTitle('home',
    movies.data && shows.data ? [...movies.data, ...shows.data] : null,
  );
  const featuredId = featuredTitle?.id;
  const featured = useQuery({
    ...tmdbQueries.details(featuredTitle?.mediaType ?? 'movie', featuredId ?? 0),
    enabled: featuredId != null,
    // The list already has its name, artwork and synopsis.
    placeholderData: featuredTitle ? partialDetails(featuredTitle) : undefined,
  });
  const featuredDetails = featured.isPlaceholderData ? undefined : featured.data;

  // Something in progress takes the hero: the highest card in Continue
  // Watching with something to play. A show gets the episode strip, a
  // movie the featured hero with Continue.
  const { entries, settled } = useContinueWatching();
  const resumeEntry = heroEntry(entries);
  const resumeTitle = useQuery({
    ...tmdbQueries.details(resumeEntry?.item.mediaType ?? 'tv', resumeEntry?.item.mediaId ?? 0),
    enabled: resumeEntry != null,
  });
  // Decide the hero once the library is known, so it does not swap under
  // the viewer a moment after the page appears.
  const libraryPending =
    !connectionChecked || (connection != null && (library == null || !settled));

  const resumed = resumeEntry && resumeTitle.data ? { entry: resumeEntry, title: resumeTitle.data } : null;

  // Proactively warm the Home featured hero's preview clip in the background
  // as soon as its details resolve (even when Continue Watching takes the hero,
  // or before FeaturedHero finishes waiting on the library), so visiting Home
  // or navigating back starts the hero preview immediately from disk cache.
  useEffect(() => {
    if (!connection || !featuredDetails) return;
    const timer = window.setTimeout(() => {
      void warmPreviewClip(connection, featuredDetails);
    }, resumed ? 2_500 : 0);
    return () => window.clearTimeout(timer);
  }, [connection, featuredDetails, resumed]);

  useEffect(preloadPlayer, []);

  const error = movies.error ?? shows.error;
  if (error) {
    return (
      <CatalogError
        message={error instanceof Error ? error.message : 'Could not load the catalogue.'}
      />
    );
  }

  const loading =
    !movies.data ||
    !shows.data ||
    libraryPending ||
    (resumeEntry != null && resumeTitle.isLoading) ||
    (!resumed && (featuredTitle === undefined || (featuredId != null && featured.isLoading)));
  if (loading) return <HomeSkeleton />;

  return (
    <div className="min-h-dvh bg-background text-white" id="top">
      {resumed?.title.mediaType === 'tv' ? (
        <EpisodeStripHero entry={resumed.entry} show={resumed.title} />
      ) : resumed ? (
        <FeaturedHero item={resumed.title} kind="Continue Watching" />
      ) : featured.data ? (
        <FeaturedHero item={featured.data} partial={featured.isPlaceholderData} />
      ) : null}

      <div className="relative space-y-10 px-6 sm:px-10">
        <ServicesRow className="pt-4" />
        <ContinueWatching className="pt-2" excludeKey={resumed?.entry.item.key} />
        <WatchLaterList />
        <MotionReveal>
          <section id="movies" className="scroll-mt-24">
            <MediaRow title="Trending" items={movies.data} />
          </section>
        </MotionReveal>
        <MotionReveal>
          <section id="series" className="scroll-mt-24">
            <MediaRow title="Binge-Worthy TV" items={shows.data} />
          </section>
        </MotionReveal>
      </div>
    </div>
  );
}

function HomeSkeleton() {
  return (
    <div className="min-h-dvh bg-background text-white">
      <HeroSkeleton />
      <MediaRowsSkeleton rows={2} />
    </div>
  );
}
