import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import type { MediaSummary } from '@cubo/core';
import { QueryClient } from '@tanstack/react-query';
import { partialDetailsFromLists } from './partial-details';

const card = (mediaType: 'movie' | 'tv', id: number): MediaSummary => ({
  id,
  mediaType,
  title: `${mediaType} ${id}`,
  overview: 'About something.',
  posterPath: '/p.jpg',
  backdropPath: '/b.jpg',
  releaseDate: '2025-01-01',
  voteAverage: 8,
});

test('partial details come from any list that was loaded', () => {
  const client = new QueryClient();
  client.setQueryData(['tmdb', 'trending', 'movie'], [card('movie', 1), card('movie', 2)]);
  client.setQueryData(['tmdb', 'discover', 'page', {}], { page: 1, results: [card('tv', 2)] });
  client.setQueryData(['tmdb', 'season', 2, 1], [{ id: 2, name: 'Episode 1' }]);

  assert.equal(partialDetailsFromLists(client, 'movie', 2)?.title, 'movie 2');
  assert.equal(partialDetailsFromLists(client, 'tv', 2)?.title, 'tv 2');
  // No id to look sources up with: nothing starts warming on a guess.
  assert.equal(partialDetailsFromLists(client, 'tv', 2)?.imdbId, null);
  assert.equal(partialDetailsFromLists(client, 'tv', 1), undefined);
});
