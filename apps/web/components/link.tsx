import { forwardRef, useEffect, useRef } from 'react';
import { Link as RouterLink, type LinkProps as RouterLinkProps } from 'react-router';
import { armWatchSession, isWatchHref } from '@/lib/background-playback';
import { warmPreviewForHref } from '@/lib/preview-clip';
import { prefetchHref } from '@/lib/queries';
import { useOptionalCore } from './core-provider';

export interface LinkProps extends Omit<RouterLinkProps, 'to'> {
  href: string;
}

/** Accepts `href` so `@cubo/ui` components stay framework-neutral. Hovering or
 *  focusing a title link warms its details cache (120 ms) and starts warming
 *  its daily preview clip on Core (450 ms) so navigation & previews feel instant. */
export const Link = forwardRef<HTMLAnchorElement, LinkProps>(function Link(
  { href, onPointerEnter, onPointerLeave, onFocus, onClick, ...rest },
  ref,
) {
  const core = useOptionalCore();
  const hoverPrefetchTimer = useRef<number | null>(null);
  const hoverPreview = useRef<AbortController | null>(null);
  const hoverPreviewTimer = useRef<number | null>(null);

  const clearTimers = () => {
    hoverPreview.current?.abort();
    hoverPreview.current = null;
    if (hoverPrefetchTimer.current !== null) {
      window.clearTimeout(hoverPrefetchTimer.current);
      hoverPrefetchTimer.current = null;
    }
    if (hoverPreviewTimer.current !== null) {
      window.clearTimeout(hoverPreviewTimer.current);
      hoverPreviewTimer.current = null;
    }
  };

  useEffect(() => clearTimers, [href]);

  return (
    <RouterLink
      ref={ref}
      to={href}
      onPointerEnter={(event) => {
        clearTimers();
        hoverPrefetchTimer.current = window.setTimeout(() => {
          hoverPrefetchTimer.current = null;
          prefetchHref(href);
        }, 120);
        if (core?.connection) {
          const connection = core.connection;
          hoverPreviewTimer.current = window.setTimeout(() => {
            hoverPreviewTimer.current = null;
            hoverPreview.current = new AbortController();
            warmPreviewForHref(connection, href, hoverPreview.current.signal);
          }, 450);
        }
        onPointerEnter?.(event);
      }}
      onPointerLeave={(event) => {
        clearTimers();
        onPointerLeave?.(event);
      }}
      onFocus={(event) => {
        clearTimers();
        prefetchHref(href);
        onFocus?.(event);
      }}
      onClick={(event) => {
        clearTimers();
        // The Play click is the user gesture that lets a hidden tab keep
        // loading and start audible playback a minute later.
        if (isWatchHref(href)) armWatchSession();
        onClick?.(event);
      }}
      {...rest}
    />
  );
});
