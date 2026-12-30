/**
 * Release schedule for the shows the viewer is watching. A show counts as
 * "watching" once any episode is in the history, whether or not it is still
 * in Continue Watching — finishing an episode does not finish the show. Shows
 * with nothing left to air simply contribute no entries.
 */
import type { Episode, LibraryItem, MediaDetails } from '@cubo/core';
import { addDays, dayKey, parseCalendarDate } from './air-date';
import { releaseAt, type Times, type CoreClock } from './episode-releases';
export { addDays, dayKey } from './air-date';

export interface ScheduleEntry {
  key: string;
  showId: number;
  title: string;
  backdropPath: string | null;
  posterPath: string | null;
  season: number;
  episode: number;
  name: string;
  /** `YYYY-MM-DD`, local calendar day. */
  airDate: string;
  time?: string;
  date: Date;
}

/** TV shows in the history, most recently watched first. */
export function watchingShowIds(history: LibraryItem[] | undefined): number[] {
  const latest = new Map<number, number>();
  for (const item of history ?? []) {
    if (item.mediaType !== 'tv') continue;
    latest.set(item.mediaId, Math.max(latest.get(item.mediaId) ?? 0, item.lastWatchedAt));
  }
  return [...latest.entries()].sort((a, b) => b[1] - a[1]).map(([id]) => id);
}

export function startOfDay(date: Date): Date {
  const day = new Date(date);
  day.setHours(0, 0, 0, 0);
  return day;
}

/**
 * One entry per episode airing on or after `from`, sorted by day then show.
 * `episodes` is the season the show's next episode belongs to; when it is
 * missing (still loading, request failed) the next episode alone stands in.
 */
export function scheduleEntries(
  shows: { details: MediaDetails; episodes: Episode[] | undefined }[],
  from: Date,
  zone?: { clock: CoreClock; times: Times },
): ScheduleEntry[] {
  const floor = startOfDay(from).getTime();
  const entries: ScheduleEntry[] = [];
  for (const { details, episodes } of shows) {
    const next = details.nextEpisode;
    if (!next) continue;
    const candidates = episodes?.length ? episodes : [next];
    for (const candidate of candidates) {
      const at = zone && releaseAt(details.imdbId, candidate, zone.times);
      const day = zone && at != null ? zone.clock.day(at) : candidate.airDate;
      const date = parseCalendarDate(day);
      if (!date || date.getTime() < floor) continue;
      entries.push({
        key: `${details.id}:${candidate.seasonNumber}:${candidate.episodeNumber}`,
        showId: details.id,
        title: details.title,
        backdropPath: details.backdropPath,
        posterPath: details.posterPath,
        season: candidate.seasonNumber,
        episode: candidate.episodeNumber,
        name: candidate.name,
        airDate: dayKey(date),
        time: zone && at != null ? zone.clock.time(at) : undefined,
        date,
      });
    }
  }
  return entries.sort(
    (a, b) =>
      a.date.getTime() - b.date.getTime() ||
      a.title.localeCompare(b.title) ||
      a.episode - b.episode,
  );
}

/** Entries bucketed by `dayKey`. */
export function entriesByDay(entries: ScheduleEntry[]): Map<string, ScheduleEntry[]> {
  const days = new Map<string, ScheduleEntry[]>();
  for (const entry of entries) {
    const bucket = days.get(entry.airDate);
    if (bucket) bucket.push(entry);
    else days.set(entry.airDate, [entry]);
  }
  return days;
}

/** Monday on or before `date`. */
export function startOfWeek(date: Date): Date {
  const day = startOfDay(date);
  return addDays(day, -((day.getDay() + 6) % 7));
}

/** Whole weeks (Monday first) covering the month that contains `month`. */
export function monthGrid(month: Date): Date[] {
  const first = new Date(month.getFullYear(), month.getMonth(), 1);
  const last = new Date(month.getFullYear(), month.getMonth() + 1, 0);
  const start = startOfWeek(first);
  const days: Date[] = [];
  for (let day = start; day <= last || days.length % 7 !== 0; day = addDays(day, 1)) {
    days.push(day);
  }
  return days;
}
