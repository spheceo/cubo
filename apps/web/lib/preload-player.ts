import { queryOptions } from '@tanstack/react-query';
import { queryClient } from './queries';

/** The small watch route can request metadata while the controls load.
 *  An idle preload and a click share the same import and ready result. */
export const playerModule = queryOptions({
  queryKey: ['watch-screen'],
  queryFn: () => import('@/components/watch-screen'),
  staleTime: Infinity,
  gcTime: Infinity,
  structuralSharing: false,
});

/** Loads the player's code while the viewer is still choosing, so that
 *  pressing Play does not begin with a download. */
let done = false;

export function preloadPlayer(): void {
  if (done) return;
  done = true;
  const load = () => {
    void queryClient.prefetchQuery(playerModule);
    void import('hls.js').catch(() => undefined);
  };
  // Safari has no requestIdleCallback.
  if ('requestIdleCallback' in window) window.requestIdleCallback(load, { timeout: 4_000 });
  else globalThis.setTimeout(load, 1_500);
}
