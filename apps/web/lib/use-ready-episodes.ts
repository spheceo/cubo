import type { MediaDetails, Episode } from '@cubo/core';
import { useQueries } from '@tanstack/react-query';
import { useCore } from '@/components/core-provider';
import { savedAudioTarget } from './audio-choice';
import { dateOffset, releaseAt, type EpisodeRelease } from './episode-releases';
import { streamQueries } from './queries';
import { rankForPlayback } from './source-prefetch';
import { useBroadcastTimes, useReleaseClock } from './use-release-clock';

/** One target per show. Check the same audio and device constraints as
 * Play, without opening a session or warming an unreleased episode. */
export function useReadyEpisodes(targets: Pick<EpisodeRelease, 'show' | 'first' | 'season'>[]) {
  const { connection } = useCore();
  const checks = targets.filter(({ show }) => show.imdbId);
  const sources = useQueries({
    queries: checks.map(({ show, first, season }) => ({
      ...streamQueries.streams('tv', show.imdbId!, season, first),
      refetchInterval: 2 * 60_000,
      refetchOnWindowFocus: true,
      retry: false,
    })),
  });
  const ready = new Set<number>();
  checks.forEach(({ show, season, first }, index) => {
    const found = sources[index].data;
    if (found?.length && rankForPlayback(found, null, connection, {
      originalLanguage: show.originalLanguage, season, episode: first,
      audio: savedAudioTarget('tv', show.id, show.originalLanguage),
    }).length) ready.add(show.id);
  });
  return ready;
}

/** The existing credits prompt handles older episodes. For a release on
 * Core's current day, check that the next episode is actually available. */
export function useTodaySuccessor(
  show: MediaDetails | undefined, episodes: Episode[] | undefined, season?: number, episode?: number,
) {
  const { connection } = useCore();
  const next = episode && season ? episodes?.find((item) =>
    item.seasonNumber === season && item.episodeNumber === episode + 1) : undefined;
  const { clock, today, now } = useReleaseClock(connection?.timeZone, !!next);
  const nearby = next && next.airDate >= dateOffset(today, -1) && next.airDate <= dateOffset(today, 1);
  const { times, pending } = useBroadcastTimes(show && nearby ? [show] : [], today);
  const at = show && next ? releaseAt(show.imdbId, next, times) : undefined;
  const day = at != null ? clock.day(at) : next?.airDate;
  const check = show && next && day === today && (at != null ? now >= at : !pending.has(show.id));
  const ready = useReadyEpisodes(check ? [{ show, season: next.seasonNumber, first: next.episodeNumber }] : []);
  if (!show || !nearby || !day) return undefined;
  if (at == null && pending.has(show.id)) return false;
  return day < today || ready.has(show.id);
}
