import { backdropUrl, posterUrl, type MediaSummary } from '@cubo/core';
import { useMemo, useState, type SyntheticEvent } from 'react';

/** Match the image each layout actually renders. Let the existing lazy images
 * report broken URLs so browsing needs no extra probes or permanent blacklist. */
export function useBrowseArtwork() {
  const [failed, setFailed] = useState<ReadonlySet<string>>(() => new Set());
  return useMemo(() => ({
    hasPoster: ({ posterPath }: Pick<MediaSummary, 'posterPath'>) =>
      !!posterPath?.trim() && !failed.has(posterUrl(posterPath, 'w342')),
    hasBackdrop: ({ backdropPath }: Pick<MediaSummary, 'backdropPath'>) =>
      !!backdropPath?.trim() && !failed.has(backdropUrl(backdropPath, 'w780')),
    hasHero: ({ backdropPath }: Pick<MediaSummary, 'backdropPath'>) =>
      !!backdropPath?.trim() && !failed.has(backdropUrl(backdropPath, 'w1280')),
    onErrorCapture(event: SyntheticEvent) {
      if (!(event.target instanceof HTMLImageElement)) return;
      const src = event.target.getAttribute('src');
      if (src) setFailed((current) => current.has(src) ? current : new Set(current).add(src));
    },
  }), [failed]);
}

export type BrowseArtwork = ReturnType<typeof useBrowseArtwork>;
