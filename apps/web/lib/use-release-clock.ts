import type { MediaDetails } from '@cubo/core';
import { useQueries } from '@tanstack/react-query';
import { useEffect, useMemo, useState } from 'react';
import { broadcastTimes, coreClock, dateOffset, releaseAt } from './episode-releases';

export function useReleaseClock(timeZone?: string, active = true) {
  const clock = useMemo(() => coreClock(timeZone), [timeZone]);
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!active) return;
    let timer: number;
    const tick = () => {
      window.clearTimeout(timer);
      if (document.hidden) return;
      const time = Date.now();
      setNow(time);
      timer = window.setTimeout(tick, 60_000 - time % 60_000);
    };
    tick();
    document.addEventListener('visibilitychange', tick);
    return () => {
      window.clearTimeout(timer);
      document.removeEventListener('visibilitychange', tick);
    };
  }, [active]);
  return { now, clock, today: clock.day(now) };
}

const NO_TIMES = new Map<string, number>();

/** One public schedule per country/day. Match IMDb ids locally, without
 * sending the viewer's watch list, credentials or referring page. */
export function useBroadcastTimes(shows: MediaDetails[], today: string) {
  const earliest = dateOffset(today, -1);
  const latest = dateOffset(today, 7);
  const schedules = new Map<string, number[]>();
  for (const show of shows) {
    const country = show.originCountry;
    if (!show.imdbId || !country || !/^[A-Z]{2}$/.test(country)) continue;
    for (const episode of [show.lastEpisode, show.nextEpisode]) {
      if (!episode || episode.airDate < earliest || episode.airDate > latest
        || !/^\d{4}-\d{2}-\d{2}$/.test(episode.airDate)
        || releaseAt(show.imdbId, episode, NO_TIMES) != null) continue;
      const schedule = `${episode.airDate}:${country}`;
      schedules.set(schedule, [...(schedules.get(schedule) ?? []), show.id]);
    }
  }
  const keys = [...schedules.keys()].sort().slice(0, 8);
  const results = useQueries({
    queries: keys.map((schedule) => {
      const [date, country] = schedule.split(':');
      return {
        queryKey: ['broadcast', date, country],
        queryFn: async () => {
          const response = await fetch(`https://api.tvmaze.com/schedule?country=${country}&date=${date}`, {
            credentials: 'omit', referrerPolicy: 'no-referrer', signal: AbortSignal.timeout(5000),
          });
          if (!response.ok) throw new Error('Broadcast schedule unavailable');
          return broadcastTimes(await response.json());
        },
        retry: false,
        staleTime: 60 * 60 * 1000,
      };
    }),
  });
  const times = new Map(results.flatMap(({ data }) => data ?? []));
  const pending = new Set(results.flatMap(({ isLoading }, index) =>
    isLoading ? schedules.get(keys[index]) ?? [] : []));
  return { times, pending };
}
