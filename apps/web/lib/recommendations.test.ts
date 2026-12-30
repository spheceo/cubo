import assert from 'node:assert/strict';
import test from 'node:test';
import { normalizeDetails, type LibraryItem, type MediaSummary } from '@cubo/core';
import { recommend, recommendationSeeds, titleKey, type SeedCatalog } from './recommendations';
import { continueWatchingCandidates } from './library';

const today = '2026-12-30';
const now = Date.parse(today);
const day = 86_400_000;

function watched(mediaId: number, progress = 1, ago = 0, episode = 1): LibraryItem {
  return {
    key: `tv:${mediaId}:1:${episode}`, mediaType: 'tv', mediaId, season: 1, episode,
    title: `Show ${mediaId}`, lastWatchedAt: now - ago * day, progress,
    positionSeconds: 3600 * progress, durationSeconds: 3600,
  } as LibraryItem;
}

function title(id: number, patch: Partial<MediaSummary> = {}): MediaSummary {
  return {
    id, mediaType: 'tv', title: `Series ${id}`, overview: 'A remote village disappears.',
    genreIds: [18, 9648], posterPath: '/poster', backdropPath: '/art',
    voteAverage: 8, voteCount: 500, releaseDate: '2023-02-01', ...patch,
  };
}

function source(id: number, related: MediaSummary[]): SeedCatalog {
  return {
    item: watched(id), weight: 1, related,
    details: normalizeDetails({
      id, name: `Show ${id}`, overview: 'A village disappears without warning.',
      genres: [{ name: 'Drama', id: 18 }, { name: 'Mystery', id: 9648 }],
    }, 'tv'),
  };
}

test('one seed per title, bounded by four, with completion, recency and diminishing returns', () => {
  const history = [
    watched(1, 0.1), watched(2, 1, 40), watched(3, 1, 5),
    watched(4, 1, 1), watched(4, 1, 2, 2), watched(5, 0.4), watched(6, 1, 500),
  ];
  assert.deepEqual(recommendationSeeds(history, now).map((s) => s.item.mediaId), [4, 3, 2, 5]);
  const binge = Array.from({ length: 500 }, (_, i) => watched(7, 1, 1, i + 1));
  const seeds = recommendationSeeds([...binge, ...history], now);
  assert.deepEqual(seeds.map((s) => s.item.mediaId), [7, 4, 3, 2]);
  assert.ok(seeds[0].weight < 1);
  assert.deepEqual(recommendationSeeds([watched(1, 0.01), watched(2, 0.2)], now), []);
});

test('hidden titles inform ranking, all starts are excluded, and movie and TV IDs are independent', () => {
  const history = [watched(1), watched(2, 0.01)];
  assert.equal(continueWatchingCandidates(history, 'tv', ['tv:1']).length, 1);
  const seed = recommendationSeeds(history, now)[0];
  const movie = title(1, { mediaType: 'movie' });
  const results = recommend(history, [{ ...seed, related: [title(2), title(3), title(3)] }],
    [title(1), movie, title(2)], today);
  assert.deepEqual(results.fallback.map(titleKey), ['movie:1']);
  assert.deepEqual(results.picks.map(titleKey), ['tv:3']);
  assert.equal(results.rows[0].seed.mediaId, 1);
});

test('shared evidence, genre and synopsis can move a result ahead of a popular first listing', () => {
  const unrelated = title(7, { genreIds: [35], overview: 'Standup comedy', voteAverage: 10, voteCount: 2 });
  const shared = title(8);
  const onlyB = title(9, { overview: 'Exploring fantasy kingdoms.' });
  const results = recommend([watched(1), watched(2)],
    [source(1, [unrelated, shared]), source(2, [onlyB, shared])], [], today);
  assert.equal(results.picks[0].id, 8);
  assert.equal(results.picks.length, 3);
  assert.deepEqual(results.rows[0].titles.map((item) => item.id), [8, 7]);
  assert.deepEqual(results.rows[1].titles.map((item) => item.id), [8, 9]);
});

test('no spurious recommendations on a new profile or when only broad genres match', () => {
  const fresh = recommend([], [], [title(1)], today);
  assert.deepEqual(fresh.picks, []);
  assert.deepEqual(fresh.rows, []);
  assert.deepEqual(fresh.fallback.map(titleKey), ['tv:1']);
  const trending = [title(2, { overview: 'Very different plot.' }), title(3), title(4, { releaseDate: '2027-01-01' }),
    title(5, { backdropPath: null, posterPath: null }), title(6, { releaseDate: '' })];
  const results = recommend([watched(1)], [source(1, [])], trending, today);
  assert.deepEqual(results.picks.map(titleKey), ['tv:3']);
  assert.deepEqual(results.fallback.map(titleKey), ['tv:2', 'tv:3']);
});
