import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import {
  connectCoreEndpoint,
  coreServesPage,
  sameCoreConnection,
  createSession,
  heartbeatSession,
  InsufficientStorageError,
  prefetchSource,
  SessionGoneError,
  pickDiscoveredCore,
  sessionSubtitleWindow,
  syncSessionSubtitles,
  waitForSession,
} from './local-engine';

const connection = {
  baseUrl: 'http://127.0.0.1:8765', port: 8765, token: 'test', version: 'test', transcode: true, sessions: true,
};

test('storage errors stay distinguishable from source failures throughout startup', async () => {
  const originalFetch = globalThis.fetch;
  let requests = 0;
  globalThis.fetch = (async (_url, init) => {
    requests += 1;
    return init?.method === 'POST'
      ? Response.json({ error: 'Free disk space before trying playback again.' }, { status: 507 })
      : Response.json({ id: 'test', phase: 'failed', error: { code: 'disk_full', message: 'Free disk space before trying playback again.' } });
  }) as typeof fetch;
  try {
    for (const request of [
      () => createSession(connection, { magnet: 'magnet:test', hevc: false }),
      () => waitForSession(connection, 'test'),
    ]) {
      await assert.rejects(request, (error: unknown) =>
        error instanceof InsufficientStorageError && error.message.includes('Free disk space'));
    }
    assert.equal(requests, 2);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('Vite on localhost prefers the just-dev Core that advertised :4200', () => {
  const persist = { baseUrl: 'http://127.0.0.1:8765', webUrl: null };
  const justDev = { baseUrl: 'http://127.0.0.1:8764', webUrl: 'http://127.0.0.1:4200' };
  assert.equal(
    pickDiscoveredCore([persist, justDev], { hostname: 'localhost', port: '4200' }),
    justDev,
  );
  assert.equal(pickDiscoveredCore([persist], { hostname: 'localhost', port: '4200' }), persist);
  assert.equal(coreServesPage('http://127.0.0.1:4200', { hostname: 'localhost', port: '4200' }), true);
  assert.equal(coreServesPage('http://127.0.0.1:4200', { hostname: 'localhost', port: '4300' }), false);
});

test('ordinary source failures remain eligible for fallback', async () => {
  const originalFetch = globalThis.fetch;
  globalThis.fetch = (async () => Response.json({ error: 'Source unavailable' }, { status: 502 })) as typeof fetch;
  try {
    await assert.rejects(() => createSession(connection, { magnet: 'magnet:test', hevc: false }), (error: unknown) =>
      error instanceof Error && !(error instanceof InsufficientStorageError));
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('embedded captions use authenticated session requests without tokens in URLs', async () => {
  const original = globalThis.fetch;
  let path = '';
  let auth: string | null = null;
  globalThis.fetch = (async (url, init) => {
    path = String(url);
    auth = new Headers(init?.headers).get('authorization');
    return Response.json({ startSeconds: 2, endSeconds: 32, cues: [] });
  }) as typeof fetch;
  try {
    await sessionSubtitleWindow(connection, 'a b', 3, 12.75, new AbortController().signal);
    assert.equal(path, 'http://127.0.0.1:8765/v1/sessions/a%20b/subtitles/3?positionSeconds=12.75');
    assert.equal(auth, 'Bearer test');
  } finally {
    globalThis.fetch = original;
  }
});

test('a client with an older Core rejects a large offset from only seconds of dialogue', async () => {
  const original = globalThis.fetch;
  const result = { trackId: 'track', audioDurationSeconds: 11.9, offsetSeconds: -107.68 };
  globalThis.fetch = (async () => Response.json(result)) as typeof fetch;
  const request = () => syncSessionSubtitles(connection, 'episode', {
    positionSeconds: 0, maxOffsetSeconds: 120, candidates: [{ id: 'track', cues: [] }],
  });
  try {
    assert.equal(await request(), null);
    result.audioDurationSeconds = 59;
    assert.equal(await request(), null);
    result.offsetSeconds = -0.32;
    assert.equal((await request())?.offsetSeconds, -0.32);
    result.trackId = 'previous-episode';
    assert.equal(await request(), null);
  } finally {
    globalThis.fetch = original;
  }
});

test('a heartbeat accepts available ranges with or without a backup hint', async () => {
  const originalFetch = globalThis.fetch;
  let backupAtSeconds: number | null | undefined;
  globalThis.fetch = (async () => Response.json({
    availableRanges: [[0, 5], null, [12, 15]], backupAtSeconds,
  })) as typeof fetch;
  try {
    const ranges = [{ start: 0, end: 5 }, { start: 12, end: 15 }];
    const send = () => heartbeatSession(connection, 'watching', 14, true);
    assert.deepEqual(await send(), { ranges, backupAtSeconds: undefined });
    backupAtSeconds = null;
    assert.deepEqual(await send(), { ranges, backupAtSeconds: undefined });
    backupAtSeconds = 15;
    assert.deepEqual(await send(), { ranges, backupAtSeconds });
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('a paused heartbeat signals expiry only for a lost or invalid session', async () => {
  const originalFetch = globalThis.fetch;
  const controller = new AbortController();
  let status = 404;
  let call: RequestInit | undefined;
  globalThis.fetch = (async (_url, init) => {
    call = init;
    return new Response(null, { status });
  }) as typeof fetch;
  try {
    const send = () => heartbeatSession(connection, 'lost', 49, false, controller.signal);
    await assert.rejects(send, SessionGoneError);
    assert.deepEqual(JSON.parse(String(call?.body)), { positionSeconds: 49, playing: false });
    assert.equal(call?.signal, controller.signal);
    status = 401;
    await assert.rejects(send, SessionGoneError);
    status = 503;
    assert.equal(await send(), null);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('an episode warm-up retains its parent session and can retry after a rejected request', async () => {
  const originalFetch = globalThis.fetch;
  const request = { magnet: 'magnet:test', nextForSession: 'first', hevc: false };
  let status = 503;
  let body: unknown;
  globalThis.fetch = (async (_url, init) => {
    body = JSON.parse(String(init?.body));
    return new Response(null, { status });
  }) as typeof fetch;
  try {
    assert.equal(await prefetchSource(connection, request), false);
    status = 204; // Core deferred the next episode while the current one catches up.
    assert.equal(await prefetchSource(connection, request), false);
    status = 202;
    assert.equal(await prefetchSource(connection, request), true);
    assert.deepEqual(body, request);
  } finally {
    globalThis.fetch = originalFetch;
  }
});

test('only concurrent connection checks are shared, and changed credentials invalidate a connection', async () => {
  const previousWindow = Object.getOwnPropertyDescriptor(globalThis, 'window');
  const originalFetch = globalThis.fetch;
  const probes: string[] = [];
  Object.defineProperty(globalThis, 'window', { configurable: true, value: {
    location: new URL(connection.baseUrl), setTimeout, clearTimeout,
  } });
  globalThis.fetch = (async (url) => {
    probes.push(String(url));
    return Response.json({ name: 'cubo-core', sessionToken: 'token-' + probes.length, sessions: true });
  }) as typeof fetch;
  try {
    const connect = () => connectCoreEndpoint(connection.baseUrl);
    const [first, second] = await Promise.all([connect(), connect()]);
    assert.equal(probes.length, 1);
    assert.equal(sameCoreConnection(first, { ...second }), true);
    assert.equal(sameCoreConnection(first, { ...second, sessions: false }), false);
    assert.equal(sameCoreConnection(first, await connect()), false);
    assert.equal(probes.length, 2);
  } finally {
    globalThis.fetch = originalFetch;
    if (previousWindow) Object.defineProperty(globalThis, 'window', previousWindow);
    else delete (globalThis as { window?: unknown }).window;
  }
});
