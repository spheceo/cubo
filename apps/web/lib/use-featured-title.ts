import type { MediaSummary } from '@cubo/core';
import { useEffect, useRef, useState } from 'react';
import { nextFeatured } from './featured-selection';
import type { BrowseArtwork } from './use-browse-artwork';

/** Keep the selection through query refreshes unless its backdrop failed. */
export function useFeaturedTitle(
  scope: string, candidates: MediaSummary[] | null, hasHero: BrowseArtwork['hasHero'], today?: string,
): MediaSummary | null | undefined {
  const selected = useRef<{ scope: string; item: MediaSummary | null } | null>(null);
  const [selection, setSelection] = useState<typeof selected.current>(null);
  useEffect(() => {
    if (!candidates) return;
    const current = selected.current;
    if (current?.scope === scope && (!current.item || hasHero(current.item))) return;
    const next = { scope, item: nextFeatured(candidates.filter(hasHero), scope, Date.now(), today) };
    selected.current = next;
    setSelection(next);
  }, [scope, candidates, hasHero, today]);
  if (selection?.scope !== scope || (selection.item && !hasHero(selection.item))) return undefined;
  return selection.item;
}
