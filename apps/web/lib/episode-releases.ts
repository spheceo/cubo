import { watchHref, type Episode, type MediaDetails, type UpcomingEpisode } from '@cubo/core';
import { episodeLabel, followingEpisode, type ContinueWatchingEntry } from './library';
import { dayKey, addDays, parseCalendarDate } from './air-date';

type Airing = Pick<UpcomingEpisode, 'seasonNumber' | 'episodeNumber' | 'airDate'>;
export type Times = ReadonlyMap<string, number>;

export interface EpisodeRelease {
  show: MediaDetails;
  season: number;
  first: number;
  last: number;
  date: string;
  at?: number;
  time?: string;
  ready: boolean;
}

// TVmaze does not publish times for global streaming channels. A provider
// announcement must explicitly identify the batch, date and instant. Never
// apply one season's start time to another premiere or to an entire service.
// Prime Video, season 3, checked 2026-12-30 before and after the first drop:
// https://www.primevideo.com/detail/0P3CYGEBRJPVPXCBTT883N9SV8
const announcements: Times = new Map([
  ['tt31812476:3:6:2026-12-30', Date.parse('2026-12-30T08:00:00Z')],
  ['tt31812476:3:7:2026-12-30', Date.parse('2026-12-30T08:00:00Z')],
  ['tt31812476:3:8:2027-01-06', Date.parse('2027-01-06T08:00:00Z')],
  ['tt31812476:3:9:2027-01-06', Date.parse('2027-01-06T08:00:00Z')],
  ['tt31812476:3:10:2027-01-13', Date.parse('2027-01-13T08:00:00Z')],
]);

function key(imdb: string, episode: Airing) {
  return `${imdb}:${episode.seasonNumber}:${episode.episodeNumber}:${episode.airDate}`;
}

export function releaseAt(imdb: string | null, episode: Airing, times: Times) {
  if (!imdb) return undefined;
  const id = key(imdb, episode);
  return announcements.get(id) ?? times.get(id);
}

type Broadcast = {
  show?: { externals?: { imdb?: string | null } };
  season?: number;
  number?: number;
  airdate?: string;
  airtime?: string;
  airstamp?: string;
};

export function broadcastTimes(episodes: Broadcast[]): [string, number][] {
  const times: [string, number][] = [];
  for (const episode of episodes) {
    const imdb = episode.show?.externals?.imdb;
    const { season, number, airdate, airtime, airstamp } = episode;
    // A date without airtime can still have an artificial noon airstamp.
    if (!imdb || !season || !number || !airdate || !airtime || !airstamp
      || !/^([01]\d|2[0-3]):[0-5]\d$/.test(airtime)
      || !/(Z|[+-]\d\d:\d\d)$/.test(airstamp)) continue;
    const at = Date.parse(airstamp);
    if (!Number.isFinite(at)) continue;
    times.push([key(imdb, { seasonNumber: season, episodeNumber: number, airDate: airdate }), at]);
  }
  return times;
}

export function coreClock(timeZone?: string) {
  // Older Cores and some minimal Linux images have no IANA zone configured.
  try {
    new Intl.DateTimeFormat('en', { timeZone });
  } catch {
    timeZone = undefined;
  }
  const date = new Intl.DateTimeFormat('sv-SE', { timeZone, dateStyle: 'short' });
  const time = new Intl.DateTimeFormat('en-ZA', {
    timeZone, hour: '2-digit', minute: '2-digit', hourCycle: 'h23', timeZoneName: 'short',
  });
  return { day: (ms: number) => date.format(ms), time: (ms: number) => time.format(ms) };
}

export type CoreClock = ReturnType<typeof coreClock>;

export function dateOffset(day: string, offset: number) {
  return dayKey(addDays(parseCalendarDate(day)!, offset));
}

/** A viewer may have stopped during the credits. Surface the immediate
 * successor independently of whether the current episode is "complete".
 * Never jump over episodes to a later premiere. */
export function releaseTarget(entry: ContinueWatchingEntry, show: MediaDetails) {
  if (entry.item.mediaType !== 'tv' || entry.item.mediaId !== show.id) return;
  const { season, episode } = entry.item;
  if (!season || !episode) return;
  const following = followingEpisode(show, season, episode);
  if (following) return following;
  const next = show.nextEpisode;
  if (next?.seasonNumber === season && next.episodeNumber === episode + 1) return next;
}

export function releaseFor(
  entry: ContinueWatchingEntry, show: MediaDetails, season: Episode[] | undefined,
  times: Times, clock: CoreClock,
): EpisodeRelease | undefined {
  const following = releaseTarget(entry, show);
  if (!following) return;
  const target = (episode: Airing | null) => episode?.seasonNumber === following.seasonNumber
    && episode.episodeNumber === following.episodeNumber;
  const first = season?.find(target) ?? [show.nextEpisode, show.lastEpisode].find(target);
  if (!first?.airDate) return;
  const at = releaseAt(show.imdbId, first, times);
  let last = first.episodeNumber;
  // Only contiguous episodes confirmed for the same release form a batch.
  for (const episode of season ?? []) {
    if (episode.seasonNumber !== first.seasonNumber || episode.episodeNumber !== last + 1) continue;
    if (episode.airDate !== first.airDate || releaseAt(show.imdbId, episode, times) !== at) break;
    last++;
  }
  return {
    show, season: first.seasonNumber, first: first.episodeNumber, last, ready: false,
    date: at == null ? first.airDate : clock.day(at),
    time: at == null ? undefined : clock.time(at), at,
  };
}

export function canCheckRelease(release: EpisodeRelease, today: string, now: number) {
  return release.date === today && (release.at == null || release.at <= now);
}

export function releaseCard(entry: ContinueWatchingEntry, release: EpisodeRelease): ContinueWatchingEntry {
  if (entry.kind === 'resume') return { ...entry, release };
  const { first, last, season, ready, show } = release;
  return {
    ...entry, release,
    kind: ready ? 'next' : 'waiting',
    newEpisode: ready,
    href: ready ? watchHref(show, season, first) : entry.item.detailHref,
    label: `${episodeLabel(season, first)}${last > first ? `–${last}` : ''}`,
  };
}

export function releaseStatus(release: EpisodeRelease, now: number) {
  if (release.ready) return 'Ready to watch';
  if (release.at == null) return 'Scheduled today';
  if (now >= release.at) return 'Just released';
  return `Today at ${release.time}`;
}

export function countdown(at: number, now: number) {
  const minutes = Math.ceil((at - now) / 60_000);
  if (minutes <= 0) return null;
  if (minutes < 60) return `In ${minutes} min`;
  const hours = Math.floor(minutes / 60);
  return `In ${hours}h${minutes % 60 ? ` ${minutes % 60}m` : ''}`;
}
