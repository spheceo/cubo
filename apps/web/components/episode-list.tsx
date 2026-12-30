import {
  stillUrl,
  type Episode,
  type LibraryItem,
  type SeasonSummary,
} from '@cubo/core';
import { useQuery } from '@tanstack/react-query';
import { useRef, useState } from 'react';
import { IoCalendarOutline, IoCheckmark, IoClose } from 'react-icons/io5';
import { LuGalleryVerticalEnd } from 'react-icons/lu';
import { Dropdown } from '@/components/dropdown';
import { Link } from '@/components/link';
import { useCore } from '@/components/core-provider';
import { releaseStatus, type EpisodeRelease } from '@/lib/episode-releases';
import { formatNextEpisodeLabel } from '@/lib/air-date';
import { historyForEpisode } from '@/lib/library';
import { tmdbQueries } from '@/lib/queries';
import { useDrawerDialog } from '@/lib/use-drawer-dialog';

export function EpisodeList({
  showId,
  seasons,
  initialSeason,
  initialEpisodes,
  size = 'lg',
  appearance = 'default',
  release,
}: {
  showId: number;
  seasons: SeasonSummary[];
  initialSeason: number;
  initialEpisodes?: Episode[];
  size?: 'md' | 'lg';
  appearance?: 'default' | 'primary' | 'round';
  release?: EpisodeRelease;
}) {
  const dialogRef = useRef<HTMLDialogElement>(null);
  const [season, setSeason] = useState(initialSeason);
  const { library } = useCore();

  const seasonQuery = useQuery({
    ...tmdbQueries.season(showId, season),
    initialData:
      season === initialSeason && initialEpisodes && initialEpisodes.length > 0
        ? initialEpisodes
        : undefined,
  });
  const episodes = seasonQuery.data ?? [];
  const loading = seasonQuery.isPending;
  const error = seasonQuery.error ? 'Could not load that season.' : null;

  function selectSeason(next: number) {
    if (next !== season) setSeason(next);
  }

  const [open, setOpen] = useState(false);
  useDrawerDialog(dialogRef, open);
  const openDialog = () => setOpen(true);
  const closeDialog = () => setOpen(false);

  return (
    <>
      <button
        type="button"
        onClick={openDialog}
        aria-label={appearance === 'default' ? 'Episodes' : 'View episodes'}
        className={`flex cursor-pointer items-center justify-center rounded-full font-semibold transition-colors ${
          appearance === 'primary' ? 'h-12 gap-2 bg-white px-6 text-black hover:bg-white/90'
            : appearance === 'round' ? 'size-11 bg-white/10 text-white backdrop-blur-md hover:bg-white/20'
            : `bg-surface text-white hover:bg-control ${size === 'lg' ? 'h-14 gap-3 px-7' : 'h-12 gap-2 px-5'}`
        }`}
      >
        <LuGalleryVerticalEnd size={size === 'lg' ? 22 : 20} />
        {appearance === 'primary' ? 'View episodes' : appearance === 'default' ? 'Episodes' : null}
      </button>

      <dialog
        ref={dialogRef}
        aria-label="Episodes"
        className="drawer-dialog fixed inset-0 m-0 h-dvh max-h-none w-full max-w-none bg-transparent p-0 text-white backdrop:bg-black/75"
        onCancel={(event) => {
          event.preventDefault();
          closeDialog();
        }}
        onClick={(event) => {
          if (event.target === event.currentTarget) closeDialog();
        }}
      >
        <section
          className="drawer-panel flex h-dvh w-full max-w-xl flex-col overflow-hidden bg-[#0c0c0c] shadow-[24px_0_80px_rgba(0,0,0,0.55)]"
        >
          <header className="flex shrink-0 items-center justify-between gap-4 border-b border-white/10 px-6 py-6">
            <div className="flex min-w-0 items-center gap-4">
              <h2 className="text-xl font-semibold">Episodes</h2>
              {seasons.length > 1 ? (
                <Dropdown
                  value={season}
                  options={seasons.map((entry) => ({
                    value: entry.seasonNumber,
                    label: entry.name || `Season ${entry.seasonNumber}`,
                  }))}
                  onChange={selectSeason}
                  ariaLabel="Season"
                />
              ) : null}
            </div>
            <button
              type="button"
              onClick={closeDialog}
              aria-label="Close episodes"
              className="flex h-11 w-11 shrink-0 items-center justify-center rounded-full bg-control transition-colors hover:bg-control-hover"
            >
              <IoClose size={25} />
            </button>
          </header>

          <div className="min-h-0 flex-1 touch-pan-y overflow-y-scroll overscroll-contain p-3 [-webkit-overflow-scrolling:touch] sm:p-5">
            {error ? <p className="px-3 py-4 text-faint">{error}</p> : null}
            {loading ? <p role="status" className="px-3 py-4 text-faint">Loading episodes…</p> : null}

            <ul className={`m-0 list-none space-y-2 p-0 ${loading ? 'opacity-40' : ''}`}>
              {episodes.map((episode) => (
                <EpisodeRow
                  key={episode.id}
                  showId={showId}
                  episode={episode}
                  release={release}
                  watched={historyForEpisode(
                    library?.history,
                    showId,
                    episode.seasonNumber,
                    episode.episodeNumber,
                  )}
                />
              ))}
            </ul>

            {!loading && episodes.length === 0 ? (
              <p className="px-3 py-4 text-faint">No episodes were found for this season.</p>
            ) : null}
          </div>
        </section>
      </dialog>
    </>
  );
}

/** One episode with its still, watch progress, and air date. Shared by the
 *  detail-page dialog and the in-player drawer (`compact` for the latter). */
export function EpisodeRow({
  showId,
  episode,
  watched,
  release,
  active = false,
  compact = false,
  onNavigate,
}: {
  showId: number;
  episode: Episode;
  watched?: LibraryItem;
  release?: EpisodeRelease;
  active?: boolean;
  compact?: boolean;
  onNavigate?: () => void;
}) {
  const still = stillUrl(episode.stillPath, 'w300');
  const inBatch = release && release.season === episode.seasonNumber
    && episode.episodeNumber >= release.first && episode.episodeNumber <= release.last;
  const locked = inBatch && !release.ready;
  const airs = inBatch
    ? (release.ready && episode.episodeNumber !== release.first ? null : releaseStatus(release, Date.now()))
    : formatNextEpisodeLabel(episode);
  const progress = watched ? Math.min(1, watched.completed ? 1 : watched.progress) : 0;
  const className = `group flex rounded-xl transition-colors ${locked ? '' : 'hover:bg-control'} ${
    compact ? 'gap-3 p-2.5' : 'gap-4 p-3'
  } ${active ? 'bg-control' : ''}`;
  const contents = (
    <>
      <div
        className={`relative aspect-video shrink-0 self-start overflow-hidden rounded-xl border bg-surface ${
          compact ? 'w-28 border-white/10' : 'w-32 border-white/10 sm:w-44'
        }`}
      >
        {still ? (
          <img
            src={still}
            alt=""
            loading="lazy"
            className={`h-full w-full object-cover transition-transform duration-300 group-hover:scale-105 ${
              watched?.completed ? 'opacity-70' : ''
            }`}
          />
        ) : (
          <div className="flex h-full w-full items-center justify-center">
            <IoCalendarOutline size={28} className="text-white/20" aria-hidden />
          </div>
        )}
        {watched?.completed ? (
          <div
            className="absolute right-2 top-2 flex h-6 w-6 items-center justify-center rounded-full bg-black/70 text-white"
            aria-label="Watched"
          >
            <IoCheckmark size={15} />
          </div>
        ) : progress > 0 ? (
          <div className="absolute inset-x-0 bottom-0 h-1 bg-black/45" aria-hidden>
            <div
              className="h-full bg-star"
              style={{ width: `${Math.max(4, Math.round(progress * 100))}%` }}
            />
          </div>
        ) : null}
      </div>
      <div className="min-w-0 flex-1">
        <div className="flex items-baseline gap-2">
          <span className="text-sm text-faint">E{episode.episodeNumber}</span>
          <p className="truncate font-semibold">{episode.name}</p>
        </div>
        {airs ? <p className="mt-1 text-sm text-white/70">{airs}</p> : null}
        <p className="mt-2 line-clamp-2 text-sm leading-6 text-white/60">
          {episode.overview || 'No description available.'}
        </p>
      </div>
    </>
  );
  return (
    <li>
      {locked ? (
        <div className={className} aria-disabled="true">{contents}</div>
      ) : (
        <Link
          href={`/watch/tv/${showId}?season=${episode.seasonNumber}&episode=${episode.episodeNumber}`}
          onClick={onNavigate}
          className={className}
        >
          {contents}
        </Link>
      )}
    </li>
  );
}
