import assert from 'node:assert/strict';
import test from 'node:test';
import { normalizeDetails, normalizeEpisode, type LibraryItem } from '@cubo/core';
import { continueWatchingEntries } from './library';
import {
  broadcastTimes, canCheckRelease, coreClock, countdown, releaseAt, releaseCard, releaseFor, releaseStatus,
} from './episode-releases';
import { scheduleEntries } from './schedule';

const today = '2026-12-30';
const premiere = Date.parse('2026-12-30T08:00:00Z');
const clock = coreClock('Africa/Johannesburg');
const episode = (number: number, date = today) => ({
  id: number, name: `E${number}`, season_number: 3, episode_number: number, air_date: date,
});
const show = normalizeDetails({
  id: 123, name: 'Example', external_ids: { imdb_id: 'tt31812476' },
  seasons: [{ season_number: 3, episode_count: 10 }], status: 'Returning Series',
  next_episode_to_air: episode(6), last_episode_to_air: episode(5, '2026-12-23'),
}, 'tv');
const episodes = [episode(6), episode(7), episode(8, '2027-01-06')].map(normalizeEpisode);
const times = new Map<string, number>();

function card(number: number, progress = 1, details = show) {
  const item = {
    mediaType: 'tv', mediaId: show.id, season: 3, episode: number,
    durationSeconds: 3000, positionSeconds: 3000 * progress, progress,
    watchHref: `/watch/tv/123?season=3&episode=${number}`, detailHref: '/tv/123',
    lastWatchedAt: premiere - 86_400_000,
  } as LibraryItem;
  return continueWatchingEntries([item], () => details)[0];
}

test('the release belongs to Core’s day, midnight and DST included', () => {
  assert.equal(clock.day(premiere), today);
  assert.match(clock.time(premiere), /^10:00/);
  assert.equal(coreClock('Pacific/Honolulu').day(premiere), '2026-12-29');
  const east = coreClock('America/New_York');
  assert.match(east.time(Date.parse('2026-06-15T08:00:00Z')), /^04:00/);
  assert.match(east.time(premiere), /^03:00/);
  assert.match(clock.time(Date.parse('2026-01-01T22:00:00Z')), /^00:00/);
  assert.doesNotThrow(() => coreClock('Unknown/Zone'));
});

test('one batch, with independent countdown, released and playable states', () => {
  const entry = card(5);
  const release = releaseFor(entry, show, episodes, times, clock)!;
  assert.deepEqual([release.first, release.last, release.at], [6, 7, premiere]);
  assert.equal(countdown(premiere, premiere - 900_000), 'In 15 min');
  assert.equal(countdown(premiere, premiere), null);
  assert.equal(canCheckRelease(release, today, premiere - 1), false);
  assert.equal(canCheckRelease(release, today, premiere), true);
  assert.match(releaseStatus(release, premiere - 5000), /^Today at 10:00/);
  assert.equal(releaseStatus(release, premiere), 'Just released');
  assert.equal(releaseCard(entry, release).href, '/tv/123');
  const ready = { ...release, ready: true };
  assert.equal(releaseStatus(ready, premiere), 'Ready to watch');
  assert.match(releaseCard(entry, ready).href, /season=3&episode=6/);
  assert.equal(releaseCard(entry, ready).label, 'S3 E6–7');
});

test('a partial episode retains its resume point, a viewer behind never jumps to today', () => {
  const partial = card(5, 0.93);
  const release = releaseFor(partial, show, episodes, times, clock)!;
  const result = releaseCard(partial, { ...release, ready: true });
  assert.equal(result.href, partial.href);
  assert.equal(result.kind, 'resume');
  assert.equal(result.progress, partial.progress);
  assert.equal(result.release?.first, 6);
  assert.equal(releaseFor(card(3, 0.5), show, episodes, times, clock), undefined);
});

test('a stale next pointer or a catalog already on next week does not lose the second episode', () => {
  const refreshed = { ...show, lastEpisode: episodes[1], nextEpisode: episodes[2] };
  for (const details of [show, refreshed]) {
    const result = releaseFor(card(6, 1, details), details, episodes, times, clock)!;
    assert.deepEqual([result.first, result.last, result.at], [7, 7, premiere]);
  }
  const following = releaseFor(card(7), show, episodes, times, clock)!;
  assert.equal(following.date, '2027-01-06');
  assert.equal(canCheckRelease(following, today, premiere), false);
});

test('missing times, a moved date or mismatched IDs never manufacture a clock time', () => {
  const unknown = { ...show, imdbId: 'tt1234' };
  const result = releaseFor(card(5), unknown, undefined, times, clock)!;
  assert.equal(result.time, undefined);
  assert.equal(releaseStatus(result, premiere), 'Scheduled today');
  assert.equal(releaseAt(show.imdbId, { ...episodes[0], airDate: '2026-12-31' }, times), undefined);
  assert.equal(releaseAt(null, episodes[0], times), undefined);
});

test('broadcast times require a real airtime and offset, and shift the Library day with Home', () => {
  const aired = {
    show: { externals: { imdb: 'tt123' } }, season: 3, number: 6,
    airdate: today, airtime: '20:00', airstamp: '2026-12-31T01:00:00+00:00',
  };
  const stamps = new Map(broadcastTimes([
    { ...aired, number: 7, airtime: '' }, { ...aired, number: 8, airstamp: '2026-12-30T12:00:00' }, aired,
  ]));
  assert.equal(stamps.size, 1);
  const details = { ...show, imdbId: 'tt123' };
  const result = releaseFor(card(5), details, episodes, stamps, clock)!;
  assert.equal(result.date, '2026-12-31');
  assert.equal(result.last, 6);
  assert.match(result.time!, /^03:00/);
  const entries = scheduleEntries([{ details, episodes }], new Date(2026, 11, 31), { times: stamps, clock });
  assert.equal(entries[0].airDate, result.date);
  assert.equal(entries[0].time, result.time);
});
