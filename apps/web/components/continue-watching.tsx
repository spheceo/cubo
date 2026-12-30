import { backdropUrl, logoUrl, type LibraryItem } from '@cubo/core';
import gsap from 'gsap';
import { useEffect, useRef, useState } from 'react';
import { IoCalendarOutline, IoClose, IoTicketOutline, IoTimeOutline } from 'react-icons/io5';
import { ConfirmDialog } from '@/components/confirm-dialog';
import { Link } from '@/components/link';
import type { ContinueWatchingEntry } from '@/lib/library';
import { dateOffset, releaseStatus } from '@/lib/episode-releases';
import { parseCalendarDate } from '@/lib/air-date';
import { useContinueWatching } from '@/lib/use-continue-watching';
import { queryClient, tmdbQueries } from '@/lib/queries';
import { prefetchTitle } from '@/lib/source-prefetch';
import { useCore } from './core-provider';

/** How many Continue Watching cards get warmed on page load. */
const WARM_ITEMS = 3;

function prefersReducedMotion() {
  return window.matchMedia('(prefers-reduced-motion: reduce)').matches;
}

function pinInPlace(element: HTMLElement, parent: HTMLElement) {
  const parentRect = parent.getBoundingClientRect();
  const rect = element.getBoundingClientRect();
  element.style.position = 'absolute';
  element.style.left = `${rect.left - parentRect.left}px`;
  element.style.top = `${rect.top - parentRect.top}px`;
  element.style.width = `${rect.width}px`;
  element.style.margin = '0';
  element.style.zIndex = '0';
  element.style.pointerEvents = 'none';
}

function animateRemoveFromGrid(grid: HTMLElement, card: HTMLElement): Promise<void> {
  const others = [...grid.children].filter(
    (node): node is HTMLElement => node instanceof HTMLElement && node !== card,
  );
  const first = others.map((element) => ({ element, rect: element.getBoundingClientRect() }));

  gsap.killTweensOf([card, ...others]);
  pinInPlace(card, grid);
  for (const element of others) {
    element.style.position = 'relative';
    element.style.zIndex = '1';
  }

  const last = new Map(others.map((element) => [element, element.getBoundingClientRect()]));
  for (const { element, rect } of first) {
    const next = last.get(element);
    if (!next) continue;
    const x = rect.left - next.left;
    const y = rect.top - next.top;
    if (x === 0 && y === 0) continue;
    gsap.set(element, { x, y });
  }

  return new Promise((resolve) => {
    const timeline = gsap.timeline({
      onComplete: () => {
        gsap.set(others, { clearProps: 'transform,position,zIndex' });
        resolve();
      },
    });
    if (others.length > 0) {
      timeline.to(
        others,
        { x: 0, y: 0, duration: 0.45, ease: 'power3.out', stagger: 0.04 },
        0,
      );
      timeline.to(card, { autoAlpha: 0, duration: 0.18, ease: 'power2.in' }, 0.28);
    } else {
      timeline.to(card, { autoAlpha: 0, duration: 0.28, ease: 'power2.in' }, 0);
    }
  });
}

export function ContinueWatching({ mediaType, className }: {
  mediaType?: LibraryItem['mediaType'];
  className?: string;
}) {
  const row = useContinueWatching(mediaType);
  return <ContinueWatchingRow {...row} className={className} />;
}

export function ContinueWatchingRow({
  entries: items, now, today, className = 'mt-8', schedule = false,
}: {
  entries: ContinueWatchingEntry[];
  now: number;
  today: string;
  className?: string;
  schedule?: boolean;
}) {
  const { updateContinueWatching, connection } = useCore();
  // Warm the first few play targets so "continue" starts at once: Core
  // fetches metadata, header and probe, then parks each torrent.
  const playable = items.filter((entry) => entry.kind !== 'waiting').slice(0, WARM_ITEMS);
  const warmKeys = playable
    .map((entry) => `${entry.item.mediaType}:${entry.item.mediaId}:${entry.season}:${entry.episode}`)
    .join('|');
  useEffect(() => {
    if (!connection?.sessions || !warmKeys) return;
    let cancelled = false;
    const targets = playable;
    void (async () => {
      for (const { item, season, episode, kind } of targets) {
        if (cancelled) return;
        const details = await queryClient
          .fetchQuery(tmdbQueries.details(item.mediaType, item.mediaId))
          .catch(() => null);
        if (cancelled || !details) continue;
        await prefetchTitle(connection, {
          mediaType: item.mediaType,
          mediaId: item.mediaId,
          imdbId: details.imdbId ?? item.imdbId,
          title: item.title,
          originalLanguage: details.originalLanguage,
          season,
          episode,
          watched: kind === 'resume' ? item : null,
        });
      }
    })();
    return () => {
      cancelled = true;
    };
    // `playable` is rebuilt every render; the joined keys say when it changed.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [connection, warmKeys]);
  const gridRef = useRef<HTMLDivElement>(null);
  const cardRefs = useRef(new Map<string, HTMLDivElement>());
  const busy = useRef(false);
  const [removingKey, setRemovingKey] = useState<string | null>(null);

  const [notice, setNotice] = useState<{ message: string; undo?: LibraryItem } | null>(null);
  useEffect(() => {
    if (!notice) return;
    const timer = window.setTimeout(() => setNotice(null), 7000);
    return () => window.clearTimeout(timer);
  }, [notice]);

  async function changeVisibility(item: LibraryItem, visible: boolean) {
    if (busy.current) return;
    const grid = gridRef.current;
    const card = cardRefs.current.get(item.key);
    busy.current = true;
    setRemovingKey(item.key);
    try {
      if (!visible && grid && card && items.length > 1 && !prefersReducedMotion()) {
        await animateRemoveFromGrid(grid, card);
      }
      await updateContinueWatching(item.key, visible);
      setNotice(visible ? null : { message: `${item.title} removed`, undo: item });
    } catch {
      if (card) gsap.set(card, { clearProps: 'all' });
      setNotice({ message: 'Could not update Continue Watching. Check your Core connection and version.',
        undo: visible ? item : undefined });
    } finally {
      busy.current = false;
      setRemovingKey(null);
    }
  }

  return (
    <>
      {notice ? (
        <div role="status" className="fixed inset-x-4 bottom-6 z-50 mx-auto flex w-fit max-w-[90%] items-center gap-6 rounded-2xl border border-line bg-panel px-5 py-3 text-sm text-white shadow-xl">
          <span>{notice.message}</span>
          {notice.undo ? (
            <button type="button" className="cursor-pointer font-semibold underline underline-offset-4"
              disabled={!!removingKey} onClick={() => void changeVisibility(notice.undo!, true)}>Undo</button>
          ) : null}
        </div>
      ) : null}
      {items.length > 0 ? (
        <section className={className}>
          <div className="flex items-center justify-between gap-2">
            <h2 className="text-xl font-semibold sm:text-2xl">Continue Watching</h2>
            {schedule && items.some(({ item }) => item.mediaType === 'tv') ? (
              <Link href="/library#schedule" className="flex items-center gap-2 text-sm font-medium text-muted transition-colors hover:text-white">
                <IoCalendarOutline size={17} aria-hidden /> Schedule
              </Link>
            ) : null}
          </div>
          <div ref={gridRef} className="relative isolate mt-4 grid gap-4 sm:grid-cols-2 lg:grid-cols-4">
            {items.map((entry) => (
              <ContinueWatchingCard
                key={entry.item.key}
                entry={entry}
                now={now}
                today={today}
                removing={removingKey === entry.item.key}
                cardRef={(element) => {
                  if (element) cardRefs.current.set(entry.item.key, element);
                  else cardRefs.current.delete(entry.item.key);
                }}
                onRemove={() => void changeVisibility(entry.item, false)}
              />
            ))}
          </div>
        </section>
      ) : null}
    </>
  );
}

function ContinueWatchingCard({
  entry,
  now,
  today,
  onRemove,
  cardRef,
  removing,
}: {
  entry: ContinueWatchingEntry;
  now: number;
  today: string;
  onRemove: () => void;
  cardRef: (element: HTMLDivElement | null) => void;
  removing: boolean;
}) {
  const [confirming, setConfirming] = useState(false);
  const [failedLogo, setFailedLogo] = useState<string>();

  const { item } = entry;
  const backdrop = backdropUrl(item.backdropPath, 'w780');
  const logo = logoUrl(item.logoPath, 'w300');
  const percent = Math.min(100, Math.round(entry.progress * 100));
  const minutes = Math.max(1, Math.round((item.durationSeconds - item.positionSeconds) / 60));
  const episode = [entry.label, entry.kind === 'resume' && `${minutes} min left`].filter(Boolean).join(' · ');
  const release = entry.release;
  const when = release && (release.date === dateOffset(today, 1) ? 'Tomorrow'
    : parseCalendarDate(release.date)?.toLocaleDateString(undefined, { month: 'short', day: 'numeric' }));
  const status = release && (release.date === today
    ? releaseStatus(release, now)
    : [when, release.time].filter(Boolean).join(' · '));
  const badge = release && entry.kind === 'resume'
    ? `E${release.first}${release.last > release.first ? `–${release.last}` : ''} · ${status}`
    : status;
  const title = episode ? `${item.title} · ${episode}` : item.title;
  const action = entry.kind === 'resume' ? 'Continue' : entry.kind === 'next' ? 'Play' : 'Open';

  return (
    <div ref={cardRef} className="group relative" aria-busy={removing}>
      <Link
        href={entry.href}
        aria-label={`${action} ${title}${badge ? `, ${badge}` : entry.newEpisode ? ', new episode' : ''}`}
        className="relative block aspect-video cursor-pointer overflow-hidden rounded-xl bg-white/[0.06] shadow-[0_12px_30px_rgba(0,0,0,0.28)]"
      >
        {backdrop ? (
          <img
            src={backdrop}
            alt=""
            className={`h-full w-full object-cover transition-transform duration-300 ${
              item.mediaType === 'tv'
                ? 'scale-110 group-hover:scale-[1.15]'
                : 'group-hover:scale-105'
            }`}
          />
        ) : null}
        <div className="absolute inset-0 bg-linear-to-t from-black/80 via-black/20 to-transparent" />
        {badge ? (
          <span className="absolute left-3 top-3 z-10 flex max-w-[calc(100%-4rem)] items-center gap-1.5 rounded-full bg-black/60 px-2.5 py-1 text-xs font-semibold text-white backdrop-blur-md">
            {release?.ready ? <IoTicketOutline size={15} aria-hidden /> : <IoTimeOutline size={15} aria-hidden />}
            {badge}
          </span>
        ) : entry.newEpisode ? (
          <span className="absolute left-3 top-3 z-10 flex items-center gap-1.5 rounded-full bg-black/60 px-2.5 py-1 text-xs font-semibold text-white backdrop-blur-md">
            <span aria-hidden className="size-1.5 rounded-full bg-white" />
            New episode
          </span>
        ) : null}
        <div className="absolute inset-x-0 bottom-0 p-4">
          {logo && logo !== failedLogo ? (
            <img
              src={logo}
              alt={title}
              onError={() => setFailedLogo(logo)}
              className="max-h-20 max-w-[72%] object-contain object-left-bottom"
            />
          ) : (
            <h3 className="line-clamp-2 max-w-[62%] text-xl font-semibold leading-tight text-white">
              {item.title}
            </h3>
          )}
          {episode ? (
            <p className="mt-2 text-sm font-semibold text-white/80">{episode}</p>
          ) : null}
        </div>
      </Link>
      <button
        type="button"
        aria-label="Remove from Continue Watching"
        disabled={removing}
        onClick={() => setConfirming(true)}
        className="absolute right-3 top-3 z-10 flex h-8 w-8 cursor-pointer items-center justify-center rounded-full bg-black/60 text-white backdrop-blur-md transition-all duration-200 hover:bg-black/80 focus-visible:ring-2 disabled:cursor-wait"
      >
        <IoClose size={20} />
      </button>
      {entry.kind === 'resume' ? (
        <div className="mx-auto mt-3 h-1 w-[62%] overflow-hidden rounded-full bg-[#4f4f4f]">
          <div className="h-full rounded-full bg-accent" style={{ width: `${percent}%` }} />
        </div>
      ) : null}

      {confirming ? (
        <ConfirmDialog
          title="Remove from Continue Watching?"
          description={`${item.title} will leave this list. Your watch history and progress will stay saved.`}
          onCancel={() => setConfirming(false)}
          onConfirm={() => {
            setConfirming(false);
            onRemove();
          }}
        />
      ) : null}
    </div>
  );
}
