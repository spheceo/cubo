import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { staleQueryKey } from './stale-answers';

test('an old title or season is asked for again, once in a while', () => {
  const details = '/api/tmdb/tv/7?append_to_response=external_ids,images';
  assert.deepEqual(staleQueryKey(details, 1_000), ['tmdb', 'details', 'tv', 7]);
  // The service is down and Core served the old answer again.
  assert.equal(staleQueryKey(details, 3_000), null);
  assert.deepEqual(staleQueryKey(details, 1_000_000), ['tmdb', 'details', 'tv', 7]);
  assert.deepEqual(staleQueryKey('/api/tmdb/tv/7/season/2', 1_000), ['tmdb', 'season', 7, 2]);
});

test('lists are left alone until the next visit', () => {
  assert.equal(staleQueryKey('/api/tmdb/trending/movie/week', 1_000), null);
  assert.equal(staleQueryKey('/api/tmdb/movie/popular', 1_000), null);
  assert.equal(staleQueryKey('/api/tmdb/tv/7/recommendations', 1_000), null);
});
