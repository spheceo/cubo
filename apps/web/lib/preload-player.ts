/** Loads the player's code while the viewer is still choosing, so that
 *  pressing Play does not begin with a download. */
let done = false;

export function preloadPlayer(): void {
  if (done) return;
  done = true;
  const load = () => {
    void import('@/pages/watch').catch(() => undefined);
    void import('hls.js').catch(() => undefined);
  };
  // Safari has no requestIdleCallback.
  if ('requestIdleCallback' in window) window.requestIdleCallback(load, { timeout: 4_000 });
  else globalThis.setTimeout(load, 1_500);
}
