import { backdropUrl, titleHref, watchHref, type MediaDetails } from '@cubo/core';
import { formatNextEpisodeLabel } from '@/lib/air-date';
import gsap from 'gsap';
import { useEffect, useRef, useState } from 'react';
import { IoCompassOutline } from 'react-icons/io5';
import { IoMdInformationCircleOutline } from 'react-icons/io';
import { Link } from '@/components/link';
import { formatRuntime } from '@/lib/format';
import { completedNearEnd, episodeLabel, latestHistoryForTitle, playButtonLabel, watchLaterItem } from '@/lib/library';
import { AutoPreview } from './auto-preview';
import { useCore } from './core-provider';
import { EpisodeList } from './episode-list';
import { WatchLaterButton } from './watch-later-button';
import { WatchPlayLink } from './watch-play-link';

/** Kino splits titles on a colon so the subtitle carries the display weight. */
export function HeroTitle({ title, compact = false }: { title: string; compact?: boolean }) {
  if (compact) {
    return <h1 className="max-w-[18ch] text-balance text-[clamp(2.5rem,6.5vw,5.75rem)] font-bold leading-[1.04] tracking-tight [overflow-wrap:anywhere]">{title}</h1>;
  }
  const [main, ...rest] = title.split(':');

  if (rest.length === 0) {
    return <h1 className="text-5xl font-bold sm:text-7xl lg:text-8xl">{title}</h1>;
  }

  return (
    <div className="flex-col font-bold">
      <h3 className="text-2xl sm:text-3xl">{main} :</h3>
      <h1 className="text-5xl sm:text-7xl lg:text-8xl">{rest.join(':').trim()}</h1>
    </div>
  );
}

export function FeaturedHero({
  item,
  backdropPath = item.backdropPath,
  kind: kindOverride,
  home = false,
  personalized = false,
  partial = false,
}: {
  item: MediaDetails;
  /** Keep the artwork selected from the list when full details arrive. */
  backdropPath?: string | null;
  kind?: string;
  home?: boolean;
  personalized?: boolean;
  /** Only what the list knew so far; the rest is on its way. */
  partial?: boolean;
}) {
  const artworkRef = useRef<HTMLImageElement>(null);
  const titleRef = useRef<HTMLDivElement>(null);
  const detailsRef = useRef<HTMLDivElement>(null);
  const descriptionRef = useRef<HTMLDivElement>(null);
  const [previewing, setPreviewing] = useState(false);
  const hasPreviewed = useRef(false);
  const image = backdropUrl(backdropPath, 'w1280');
  const year = item.releaseDate.slice(0, 4);
  const nextAirs = item.nextEpisode ? formatNextEpisodeLabel(item.nextEpisode) : null;
  const kind = personalized
    ? (item.mediaType === 'tv' ? 'TV Show' : 'Movie')
    : kindOverride ?? (item.mediaType === 'tv' ? (nextAirs ?? 'Featured Show') : 'Featured Movie');
  const { library } = useCore();
  const resume = latestHistoryForTitle(library?.history, item.mediaType, item.id);
  const firstSeason = item.mediaType === 'tv' ? (item.seasons[0]?.seasonNumber ?? 1) : undefined;
  const resumeSeason = resume?.season ?? firstSeason ?? 1;
  const resumeLabel = episodeLabel(resume?.season, resume?.episode);
  const playHref =
    item.mediaType === 'tv'
      ? watchHref(item, resumeSeason, resume?.episode ?? 1)
      : watchHref(item);
  // A movie part-watched continues, with the time it has left.
  const movieStarted =
    item.mediaType === 'movie' && resume != null && !completedNearEnd(resume) && resume.positionSeconds >= 5;
  const playLabel = movieStarted ? 'Continue' : playButtonLabel(item.mediaType, resume, firstSeason ?? 1);
  const minutesLeft = movieStarted
    ? Math.max(1, Math.round((resume.durationSeconds - resume.positionSeconds) / 60))
    : null;

  const details = [
    year,
    resumeLabel,
    item.mediaType === 'tv'
      ? item.numberOfSeasons
        ? `${item.numberOfSeasons} ${item.numberOfSeasons === 1 ? 'Season' : 'Seasons'}`
        : null
      : minutesLeft != null
        ? `${minutesLeft}m left`
        : formatRuntime(item.runtime),
  ].filter(Boolean) as string[];

  // Kino clears the metadata out of the way once a preview is playing, then
  // brings it back when the clip finishes.
  useEffect(() => {
    // Nothing to restore until a preview has actually taken over once.
    if (!previewing && !hasPreviewed.current) return;
    hasPreviewed.current = true;

    const targets = [detailsRef.current, descriptionRef.current].filter(Boolean);
    if (targets.length === 0) return;
    if (window.matchMedia('(prefers-reduced-motion: reduce)').matches) return;

    const delay = previewing ? 2.8 : 0;
    const tween = gsap.to(targets, {
      autoAlpha: previewing ? 0 : 1,
      height: previewing ? 0 : 'auto',
      marginTop: previewing ? 0 : '',
      y: previewing ? 20 : 0,
      duration: previewing ? 1 : 0.9,
      delay,
      ease: previewing ? 'power3.inOut' : 'power2.out',
    });
    // The title settles slightly lower over the playing clip, then returns.
    const titleTween = gsap.to(titleRef.current, {
      y: previewing ? 36 : 0,
      duration: previewing ? 1 : 0.9,
      delay,
      ease: previewing ? 'power3.inOut' : 'power2.out',
    });
    const artwork = gsap.to(artworkRef.current, {
      opacity: previewing ? 0 : 1,
      duration: 1.2,
      ease: 'power2.out',
    });

    return () => {
      tween.kill();
      titleTween.kill();
      artwork.kill();
    };
  }, [previewing]);

  return (
    <div className={home ? 'relative flex min-h-[max(510px,64dvh)] overflow-hidden' : 'relative h-[82dvh] overflow-hidden'}>
      <div className={home ? 'relative flex w-full overflow-hidden' : 'relative h-full w-full overflow-hidden'}>
        {image ? (
          <img
            ref={artworkRef}
            src={image}
            alt=""
            fetchPriority="high"
            className={`absolute inset-0 h-full w-full object-cover ${home ? 'object-[center_20%]' : ''}`}
          />
        ) : (
          <div className="absolute inset-0 bg-surface" />
        )}
        <AutoPreview
          item={item}
          videoClassName="absolute inset-0 h-full w-full object-cover"
          controlClassName={home ? 'absolute right-6 top-28 z-20 sm:bottom-10 sm:right-10 sm:top-auto' : 'absolute bottom-10 right-10 z-20'}
          onActiveChange={setPreviewing}
        />

        <div className={`relative z-10 flex w-full flex-col justify-end px-6 sm:px-10 ${home ? 'pb-8 pt-28 sm:pb-10' : 'h-full pb-6 pt-10'}`}>
          <div className={`w-[600px] max-w-full ${home ? 'space-y-4' : 'space-y-5'}`}>
            <div ref={titleRef} className="will-change-transform">
              {personalized ? (
                <p className="mb-3 flex items-center gap-2 font-semibold sm:text-lg">
                  <IoCompassOutline size={21} aria-hidden /> Picked for you
                </p>
              ) : null}
              <HeroTitle title={item.title} compact={home} />
            </div>

            <div ref={detailsRef} className="overflow-hidden">
              <div className="flex flex-wrap items-center gap-2">
                <h2 className="text-xl font-semibold">{kind}</h2>
                {details.map((detail) => (
                  <div key={detail} className="flex items-center gap-2">
                    <p>•</p>
                    <p>{detail}</p>
                  </div>
                ))}
              </div>
            </div>

            <div ref={descriptionRef} className="overflow-hidden">
              <p className="line-clamp-3">{item.overview}</p>
            </div>

            <div className={`flex flex-wrap items-center ${home ? 'gap-3' : 'gap-4'}`}>
              <WatchPlayLink href={playHref} label={playLabel} progress={resume?.progress ?? 0} />
              {item.mediaType === 'tv' && item.seasons.length > 0 ? (
                <EpisodeList
                  key={resumeSeason}
                  showId={item.id}
                  seasons={item.seasons}
                  initialSeason={resumeSeason}
                  size="md"
                />
              ) : partial && item.mediaType === 'tv' ? (
                // Holds the Episodes button's place, so the ones after it do
                // not move from under the pointer.
                <div aria-hidden="true" className="h-12 w-[129px] rounded-full bg-surface" />
              ) : null}
              <WatchLaterButton item={watchLaterItem(item)} />
              <Link
                href={titleHref(item)}
                aria-label={`More information about ${item.title}`}
                className="flex h-11 w-11 cursor-pointer items-center justify-center rounded-full bg-control"
              >
                <IoMdInformationCircleOutline size={25} />
              </Link>
            </div>
          </div>
        </div>

        <div className="pointer-events-none absolute inset-0 bg-linear-to-t from-background via-[#0a0a0a99] to-[#0a0a0a33]" />
      </div>
    </div>
  );
}
