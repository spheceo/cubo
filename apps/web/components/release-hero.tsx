import { backdropUrl, titleHref, watchHref } from '@cubo/core';
import { useRef, useState } from 'react';
import { IoChevronBack, IoChevronForward, IoTicketOutline, IoTimeOutline } from 'react-icons/io5';
import { IoMdInformationCircleOutline } from 'react-icons/io';
import { countdown, releaseStatus, type EpisodeRelease } from '@/lib/episode-releases';
import { CrossfadeImage } from './crossfade-image';
import { EpisodeList } from './episode-list';
import { HeroTitle } from './featured-hero';
import { Link } from './link';
import { WatchPlayLink } from './watch-play-link';

const circle = 'flex size-11 shrink-0 cursor-pointer items-center justify-center rounded-full bg-white/10 text-white backdrop-blur-md transition-colors hover:bg-white/20';

/** Only today's next unwatched episodes. Use the show's artwork rather
 * than a clip or still that could reveal how the new episode plays out. */
export function ReleaseHero({ releases, now }: { releases: EpisodeRelease[]; now: number }) {
  const [selectedId, setSelectedId] = useState<number | null>(null);
  const touch = useRef<{ x: number; y: number } | null>(null);
  const index = Math.max(0, releases.findIndex(({ show }) => show.id === selectedId));
  const release = releases[index];
  const { show, season, first, last, ready, at } = release;
  const count = releases.length;
  const offset = (by: number) => releases[(index + by + count) % count].show;
  const step = (by: number) => setSelectedId(offset(by).id);
  const extra = ready || at == null ? null : countdown(at, now) ?? 'Not playable yet';
  const episode = first === last ? `Episode ${first}`
    : last === first + 1 ? `Episodes ${first} & ${last}` : `Episodes ${first}–${last}`;

  return (
    <section
      aria-label="Today's releases"
      aria-roledescription={count > 1 ? 'carousel' : undefined}
      tabIndex={count > 1 ? 0 : undefined}
      className="relative isolate flex min-h-[clamp(390px,47vw,64dvh)] touch-pan-y items-end overflow-hidden px-6 pb-7 pt-28 sm:px-10 sm:pb-10"
      onKeyDown={(event) => {
        if (count < 2 || event.altKey || event.ctrlKey || event.metaKey ||
            (event.target as HTMLElement).closest('dialog')) return;
        if (event.key === 'ArrowLeft' || event.key === 'ArrowRight') {
          event.preventDefault();
          step(event.key === 'ArrowRight' ? 1 : -1);
        }
      }}
      onTouchStart={(event) => {
        const target = event.target as HTMLElement;
        const finger = event.touches[0];
        touch.current = count > 1 && event.touches.length === 1 && !target.closest('dialog, button, a')
          ? { x: finger.clientX, y: finger.clientY } : null;
      }}
      onTouchCancel={() => { touch.current = null; }}
      onTouchEnd={(event) => {
        const start = touch.current;
        touch.current = null;
        if (!start || !event.changedTouches.length) return;
        const dx = event.changedTouches[0].clientX - start.x;
        const dy = event.changedTouches[0].clientY - start.y;
        if (Math.abs(dx) > 50 && Math.abs(dx) > 1.5 * Math.abs(dy)) step(dx < 0 ? 1 : -1);
      }}
    >
      <CrossfadeImage src={backdropUrl(show.backdropPath, 'w1280') ?? ''} className="-z-30 [&_img]:object-[center_20%]" />
      <div className="pointer-events-none absolute inset-0 -z-20 bg-linear-to-r from-black/65 via-black/20 to-transparent" />
      <div className="pointer-events-none absolute inset-0 -z-10 bg-linear-to-t from-background via-black/20 to-black/20" />
      <div className="flex w-full flex-wrap items-end justify-between gap-x-6 gap-y-4">
        <div className="min-w-0 space-y-4">
          <div aria-live="polite" aria-atomic="true" className="space-y-3">
            <div className="flex flex-wrap items-center gap-x-2 gap-y-1 text-sm font-semibold sm:text-lg">
              {ready ? <IoTicketOutline size={21} aria-hidden /> : <IoTimeOutline size={21} aria-hidden />}
              {releaseStatus(release, now)}
              {extra ? <span className="font-normal text-white/75">· &nbsp;{extra}</span> : null}
            </div>
            <HeroTitle title={show.title} compact />
            <p className="flex items-center gap-3 font-medium text-white/90 sm:text-xl">
              Season {season} <span aria-hidden className="text-white/55">·</span> {episode}
            </p>
          </div>
          <div className="flex flex-wrap items-center gap-3 pt-2">
            {ready ? (
              <WatchPlayLink href={watchHref(show, season, first)} label={`Play S${season} E${first}`} />
            ) : null}
            <EpisodeList
              key={`${show.id}:${season}`}
              showId={show.id}
              seasons={show.seasons}
              initialSeason={season}
              size="md"
              release={release}
              appearance={ready ? 'round' : 'primary'}
            />
            <Link href={titleHref(show)} aria-label={`More information about ${show.title}`} className={circle}>
              <IoMdInformationCircleOutline size={25} />
            </Link>
          </div>
        </div>
        {count > 1 ? (
          <div className="ml-auto flex items-center gap-3">
            <button type="button" className={circle} onClick={() => step(-1)} aria-label={`Previous show, ${offset(-1).title}`}>
              <IoChevronBack size={21} />
            </button>
            <div className="flex items-center gap-1.5" aria-hidden>
              {releases.map(({ show }, i) => (
                <span key={show.id} className={`h-1.5 rounded-full transition-all motion-reduce:transition-none ${
                  i === index ? 'w-5 bg-white' : 'w-1.5 bg-white/40'
                }`} />
              ))}
            </div>
            <button type="button" className={circle} onClick={() => step(1)} aria-label={`Next show, ${offset(1).title}`}>
              <IoChevronForward size={21} />
            </button>
          </div>
        ) : null}
      </div>
    </section>
  );
}
