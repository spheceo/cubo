import type { LibraryItem } from '@cubo/core';
import { useQueries } from '@tanstack/react-query';
import { useEffect, useMemo, useState } from 'react';
import { useCore } from '@/components/core-provider';
import {
  CONTINUE_WATCHING_LIMIT, CONTINUE_WATCHING_MIN_SECONDS, completedNearEnd,
  continueWatchingCandidates, continueWatchingEntries, finishedShowIds, historyForEpisode,
} from './library';
import { tmdbQueries } from './queries';
import { useReadyEpisodes } from './use-ready-episodes';
import { canCheckRelease, dateOffset, releaseCard, releaseFor, releaseTarget } from './episode-releases';
import { useBroadcastTimes, useReleaseClock } from './use-release-clock';
import type { BrowseArtwork } from './use-browse-artwork';

export function useContinueWatching(mediaType?: LibraryItem['mediaType'], hasBackdrop?: BrowseArtwork['hasBackdrop']) {
  const { library, connection } = useCore();
  const { now, clock, today } = useReleaseClock(connection?.timeZone);
  const candidates = useMemo(() => {
    // Group first so a missing picture cannot revive an earlier episode.
    const titles = continueWatchingCandidates(library?.history, mediaType, library?.hiddenContinueWatching);
    return hasBackdrop ? titles.filter(hasBackdrop) : titles;
  }, [library, mediaType, hasBackdrop]);
  const resumeShows = candidates.filter((item) => !completedNearEnd(item))
    .slice(0, CONTINUE_WATCHING_LIMIT).filter((item) => item.mediaType === 'tv');
  // Keep the Home request burst bounded even with years of saved history.
  // Work through older, completed shows in batches only to fill empty slots.
  const [limit, setLimit] = useState(CONTINUE_WATCHING_LIMIT);
  const finished = finishedShowIds(candidates);
  const showIds = [...finished.slice(0, limit), ...resumeShows.map((item) => item.mediaId)];
  const shows = useQueries({
    queries: showIds.map((id) => ({
      ...tmdbQueries.details('tv', id), refetchOnWindowFocus: true,
    })),
  });
  const details = new Map(shows.flatMap(({ data }) => data ? [[data.id, data] as const] : []));
  const cards = continueWatchingEntries(candidates, (id) => details.get(id), Infinity);
  const needMore = cards.length < CONTINUE_WATCHING_LIMIT && finished.length > limit
    && shows.every((query) => !query.isLoading);
  useEffect(() => {
    if (needMore) setLimit(limit + CONTINUE_WATCHING_LIMIT);
  }, [limit, needMore]);
  const yesterday = dateOffset(today, -1);
  const tomorrow = dateOffset(today, 1);
  // A batch can already be the most recent release, with the next pointer
  // on next week. Only ask for seasons close to the viewer's next episode.
  const targets = cards.flatMap((entry) => {
    if (entry.item.mediaType !== 'tv') return [];
    const show = details.get(entry.item.mediaId);
    if (!show) return [];
    const next = releaseTarget(entry, show);
    if (!next) return [];
    const { seasonNumber: season, episodeNumber: episode } = next;
    const previous = historyForEpisode(library?.history, show.id, season, episode);
    if (previous && previous.positionSeconds >= CONTINUE_WATCHING_MIN_SECONDS) return [];
    const nearby = [show.lastEpisode, show.nextEpisode].some((airing) =>
      airing?.seasonNumber === season && airing.airDate >= yesterday && airing.airDate <= tomorrow
      && (airing.episodeNumber >= episode || entry.kind === 'waiting'));
    const upcoming = show.nextEpisode?.seasonNumber === season && show.nextEpisode.episodeNumber === episode;
    if (!nearby && !upcoming) return [];
    return [{ entry, show, season, nearby }];
  });
  const { times, pending } = useBroadcastTimes(targets.map(({ show }) => show), today);
  const seasons = useQueries({
    queries: targets.map(({ show, season, nearby }) => ({
      ...tmdbQueries.season(show.id, season), enabled: nearby,
    })),
  });
  const releases = targets.flatMap(({ entry, show }, index) => {
    const release = releaseFor(entry, show, seasons[index].data, times, clock);
    return release && release.date >= today ? [release] : [];
  });
  const ready = useReadyEpisodes(releases.filter((release) =>
    (release.at != null || !pending.has(release.show.id)) && canCheckRelease(release, today, now)));
  for (const release of releases) release.ready = ready.has(release.show.id);
  const byId = new Map(releases.map((release) => [release.show.id, release]));
  const resolving = new Set(targets.flatMap(({ show, nearby }, index) =>
    nearby && seasons[index].isLoading ? [show.id] : []));
  const entries = cards.map((card) => {
    const release = card.item.mediaType === 'tv' ? byId.get(card.item.mediaId) : null;
    if (release) return releaseCard(card, release);
    if (card.kind === 'next' && resolving.has(card.item.mediaId)) {
      return { ...card, kind: 'waiting' as const, href: card.item.detailHref, newEpisode: false };
    }
    return card;
  }).sort((a, b) => Number(b.release?.date === today) - Number(a.release?.date === today)
    || Number(b.newEpisode) - Number(a.newEpisode)).slice(0, CONTINUE_WATCHING_LIMIT);

  return {
    entries, now, today,
    releases: releases.filter((release) => release.date === today),
    settled: !needMore && shows.every((q) => !q.isLoading) && seasons.every((q) => !q.isLoading),
  };
}
