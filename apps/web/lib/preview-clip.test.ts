import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import type { MediaDetails } from '@cubo/core';
import { dailyClip } from './preview-clip';

const connection = {
  baseUrl: 'http://127.0.0.1:8765', port: 8765, token: 'test', version: 'test', transcode: true, sessions: true,
};
const item = { mediaType: 'movie', id: 1, title: 'Test', imdbId: 'tt1' } as MediaDetails;
const plan = { choiceKey: 'movie:1', target: null, fraction: 0.4, mediaKey: 'movie:1', cacheKey: 'movie-1' };

test('a hover can hand off a cached clip without a second request or a source lookup', async () => {
  const previous = globalThis.fetch;
  const requests: { signal?: AbortSignal | null; body: { sources: unknown[] } }[] = [];
  let complete!: (response: Response) => void;
  globalThis.fetch = (async (_url, init) => {
    requests.push({ signal: init?.signal, body: JSON.parse(String(init?.body)) });
    return new Promise<Response>((resolve) => { complete = resolve; });
  }) as typeof fetch;
  try {
    const hover = new AbortController();
    const first = dailyClip(connection, item, plan, hover.signal, true);
    hover.abort();
    const hero = dailyClip(connection, item, plan, new AbortController().signal);
    assert.equal(requests.length, 1);
    assert.deepEqual(requests[0].body.sources, []);
    assert.equal(requests[0].signal?.aborted, false);
    complete(Response.json({ clipUrl: '/v1/preview/movie-1.mp4', cached: true }));
    const [, { clip }] = await Promise.all([first, hero]);
    assert.equal(clip?.cached, true);
    assert.equal(requests.length, 1);
  } finally {
    globalThis.fetch = previous;
  }
});

test('leaving a preview cancels only when its final visible user leaves', async () => {
  const previous = globalThis.fetch;
  const signals: AbortSignal[] = [];
  globalThis.fetch = (async (_url, init) => {
    const signal = init!.signal!;
    signals.push(signal);
    return new Promise<Response>((_, reject) => {
      signal.addEventListener('abort', () => reject(new Error('aborted')), { once: true });
    });
  }) as typeof fetch;
  try {
    const a = new AbortController();
    const b = new AbortController();
    const first = dailyClip(connection, item, plan, a.signal);
    const second = dailyClip(connection, item, plan, b.signal);
    a.abort();
    assert.equal(signals.length, 1);
    assert.equal(signals[0].aborted, false);
    b.abort();
    assert.equal(signals[0].aborted, true);
    assert.equal((await first).clip, null);
    assert.equal((await second).clip, null);
    const c = new AbortController();
    const again = dailyClip(connection, item, plan, c.signal);
    assert.equal(signals.length, 2);
    c.abort();
    await again;
  } finally {
    globalThis.fetch = previous;
  }
});
