import type { MediaDetails, MediaSummary, MediaType } from '@cubo/core';
import type { BrowseArtwork } from '@/lib/use-browse-artwork';
import { useContinueWatching } from '@/lib/use-continue-watching';
import { ContinueWatchingRow } from './continue-watching';
import { FeaturedHero } from './featured-hero';
import { MediaRow } from './media-row';
import { MotionReveal } from './motion-reveal';

export function CatalogLanding({
  mediaType,
  artwork,
  featured,
  featuredPartial,
  sections,
}: {
  mediaType: MediaType;
  artwork: BrowseArtwork;
  featured: MediaDetails | null;
  featuredPartial: boolean;
  sections: { title: string; items: MediaSummary[] }[];
}) {
  const row = useContinueWatching(mediaType, artwork.hasBackdrop);
  return (
    <div className="min-h-dvh bg-background text-white" onErrorCapture={artwork.onErrorCapture}>
      {featured ? <FeaturedHero item={featured} partial={featuredPartial} /> : <div className="h-24" />}

      <div className="relative space-y-10 px-6 sm:px-10">
        <ContinueWatchingRow {...row} className="pt-2" />
        {sections.map((section) => {
          const items = section.items.filter(artwork.hasPoster);
          return items.length ? (
            <MotionReveal key={section.title}>
              <MediaRow title={section.title} items={items} />
            </MotionReveal>
          ) : null;
        })}
      </div>
    </div>
  );
}
