// A real release-mode test Core, local seeder, ffmpeg and built web app.
// Generated media and a synthetic catalog. A loopback relay controls each source
// independently, including its reconnects. No installed Core is involved.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { existsSync, linkSync, mkdirSync, mkdtempSync, readFileSync, rmSync, statSync } from 'node:fs';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { setTimeout as wait } from 'node:timers/promises';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';
import { audioScenarios, checkAudio, externalCaptionResponse, makeAudioFixture } from './playback-audio.mjs';

const dist = new URL('../apps/web/dist/', import.meta.url);
const mib = 1024 ** 2;
const clock = () => performance.now() / 1000;
const key = 'tv:123456:1:2';
const pack = 'Pack.S01E02.1080p.mkv';
const following = 'Pack.S01E03.1080p.mkv';
const backup = 'Safety.S01E02.1080p.mkv';
const single = 'Single.S01E02.1080p.mp4';
const compact = 'Compact.S01E02.720p.mp4';
const scenarios = {
  stale: [single, backup],
  resume: [single],
  return: [compact, backup],
  restart: [compact, backup],
  recovered: [pack, backup],
  fallback: [pack, backup],
  outage: [pack],
  slowdown: [pack],
  paced: [pack],
  handoff: [pack],
  today: [pack],
  full: [pack],
  season: [pack],
  ...audioScenarios,
};
// [start, end, KiB/s] relative to the start of each episode. The last
// slowdown in episode one overlaps the next episode's warm-up window.
const seasonLimits = [
  [[720, 860, 0], [1670, 1840, 96], [2373, 2538, 96]],
  [[370, 510, 0], [1060, 1230, 96], [2060, 2220, 96]],
];
const profile = process.argv[2] ?? 'all';
assert(profile === 'all' || profile === 'audio' || Object.hasOwn(scenarios, profile), 'Unknown playback profile');
const long = ['full', 'season'];
const cases = profile === 'audio' ? Object.keys(audioScenarios)
  : profile === 'all' ? Object.keys(scenarios).filter((s) => !long.includes(s) && !['handoff', 'today'].includes(s)
    && !Object.hasOwn(audioScenarios, s)) : [profile];
const duration = long.includes(profile) ? 2650 : Number(process.env.CUBO_LAB_SECONDS ?? 640);
assert(duration >= 640 && duration <= 7200 && duration % 10 === 0);
const outageSeconds = Number(process.env.CUBO_LAB_OUTAGE_SECONDS ?? 140);
assert(outageSeconds > 0 && outageSeconds <= 240, 'Use an outage of at most four minutes');
const root = mkdtempSync(join(tmpdir(), 'cubo-playback-'));

function fixture(file) {
  if (Object.values(audioScenarios).flat().includes(file)) return makeAudioFixture(root, file);
  const [rate, audio, keyframes] = file === single ? [7900, 'eac3', 10]
    : file === compact ? [1100, 'eac3', 10]
    : file === pack ? [4975, 'aac', 8] : [3500, 'aac', 6];
  const clip = join(root, 'clip-' + file);
  const run = (...args) => execFileSync('ffmpeg', ['-v', 'error', '-nostdin', ...args]);
  const size = file === compact ? '1280x720' : '1920x1080';
  run('-f', 'lavfi', '-i', `testsrc2=size=${size}:rate=24`, '-f', 'lavfi', '-i', 'anullsrc=r=48000:cl=stereo',
    '-t', '120', '-c:v', 'libx264', '-pix_fmt', 'yuv420p', '-threads', '4', '-preset', 'ultrafast',
    '-g', String(keyframes * 24), '-sc_threshold', '0', '-b:v', rate + 'k', '-minrate', rate + 'k',
    '-maxrate', rate + 'k', '-bufsize', rate + 'k', '-x264-params', 'nal-hrd=cbr',
    '-c:a', audio, '-b:a', '192k', '-metadata:s:a:0', 'language=eng', clip);
  run('-stream_loop', '-1', '-i', clip, '-t', String(duration), '-c', 'copy',
    ...file.endsWith('.mp4') ? ['-movflags', '+faststart'] : [], join(root, file));
  rmSync(clip);
}

// Reuse the existing ignored browser lab. Running its executable directly
// lets us release every test process and its temporary store on failure.
function testBinary() {
  const output = execFileSync('cargo', ['test', '-p', 'cubo-engine', '--release', '--no-run',
    '--locked', '--message-format=json'], { encoding: 'utf8', maxBuffer: 32 * mib });
  const artifact = output.trim().split('\n').map(JSON.parse)
    .find((m) => m.target?.name === 'cubo_engine' && m.profile?.test && m.executable);
  assert(artifact, 'Could not find the engine test executable');
  return artifact.executable;
}

async function relay(peer, rate, sockets) {
  const [host, port] = peer.split(':');
  assert.equal(host, '127.0.0.1');
  const server = net.createServer((client) => {
    const upstream = net.connect(Number(port), host);
    const close = () => { client.destroy(); upstream.destroy(); sockets.delete(client); };
    sockets.add(client);
    client.on('error', close).on('close', close);
    upstream.on('error', close).on('close', close);
    client.pipe(upstream);
    void (async () => {
      let next = 0;
      for await (const block of upstream) {
        while (!client.destroyed && rate() === 0) await wait(50);
        if (client.destroyed) break;
        const now = clock();
        next = Math.max(now - 0.002, next) + block.length / (rate() * 1024);
        if (next > now) await wait((next - now) * 1000);
        if (!client.destroyed) client.write(block);
      }
    })().catch(close);
  });
  server.listen(0, '127.0.0.1');
  await once(server, 'listening');
  return server;
}

async function run(browser, binary, scenario) {
  const files = scenarios[scenario];
  const [primary] = files;
  const audio = Object.hasOwn(audioScenarios, scenario);
  const season = scenario === 'season';
  const today = scenario === 'today';
  const returning = scenario === 'return';
  const restarting = scenario === 'restart';
  const resuming = returning || scenario === 'resume';
  const handoff = today || scenario === 'handoff' || season;
  const episodeDate = today ? new Intl.DateTimeFormat('sv-SE', { dateStyle: 'short' }).format() : '2020-01-01';
  // At 557.976s only 2s of the first verified piece are playable.
  // For longer return fixtures reproduce the reported position at 36:34.
  // The race deliberately resumes on a different file. Cross-file opens
  // preserve committed watches but discard attempts shorter than two minutes.
  const start = scenario === 'audio-race' ? 126 : audio ? 36 : today ? duration - 82.024
    : returning ? Math.min(2193.974754, duration - 362.024)
    : ['stale', 'resume', 'paced', 'handoff'].includes(scenario) ? duration - 362.024
    : ['outage', 'slowdown'].includes(scenario) ? Math.min(500, duration - 400) : 0;
  const seconds = { stale: 15, resume: 45, return: 60, restart: 10, recovered: 60, fallback: 155, outage: Math.max(330, 145 + outageSeconds),
    slowdown: 330, paced: 110, handoff: 475, today: 190, full: duration + 15, season: 2 * duration + 30 }[scenario];
  const dir = mkdtempSync(join(root, scenario + '-'));
  const seed = mkdtempSync(join(dir, 'seed-'));
  if (handoff) {
    // browser_lab seeds directories as multi-file torrents. Let Core
    // select each episode by name, regardless of filesystem ordering.
    mkdirSync(join(seed, pack));
    for (const name of [pack, following]) linkSync(join(root, pack), join(seed, pack, name));
  } else {
    for (const file of files) linkSync(join(root, file), join(seed, file));
  }
  const page = await browser.newPage({ serviceWorkers: 'block' });
  const engine = spawn(binary, ['browser_lab', '--ignored', '--nocapture'], {
    stdio: 'ignore',
    env: { ...process.env, TMPDIR: dir, CUBO_LAB_DIR: seed, CUBO_LAB_MINUTES: season ? '100' : '60',
      CUBO_LAB_PIECE_KIB: [...files].sort().map((f) => audio ? 256 : f === pack ? 16384 : 4096).join(','),
      CUBO_LAB_UPLOAD_KBPS: '128000', CUBO_LAB_CACHE_MIB: '1024' },
  });
  const exited = once(engine, 'close');
  const sockets = new Set();
  const relays = new Map();
  const selected = [], errors = [], waits = [], prefetch = [], returnRequests = [];
  let releaseSwitch;
  const pendingSwitch = new Promise((resolve) => { releaseSwitch = resolve; });
  let opened, first, stalled, lastPosition = 0, ended = false, held = false, peak = 0;
  const episodeEnds = [];
  let firstEnd, nextStart, transitionSeconds, lastSession;
  const age = () => first ? clock() - first : 0;
  function rate(file) {
    if (!opened) return 48000;
    // Enough for the previous 720p release. A newly listed 1080p file
    // can start from a warm fragment but drains it before peers catch up.
    if (returning) return clock() - opened < 40 ? 210 : 3200;
    if (file !== primary) return 6000;
    if (scenario === 'stale') return 10;
    if (scenario === 'resume') return clock() - opened < 16 ? 0 : 12000;
    if (scenario === 'fallback') return age() > 18 ? 0 : 2048;
    if (season) {
      const elapsed = nextStart ? clock() - nextStart : age();
      const limits = seasonLimits[nextStart ? 1 : 0];
      return limits.find(([from, to]) => elapsed >= from && elapsed < to)?.[2] ?? 2300;
    }
    // A 16 MiB piece needs 25 seconds. The first one only covers a
    // fraction of that at the resume position in the default fixture.
    if (today) return 5000;
    if (scenario === 'paced' || handoff) return 655;
    if (scenario === 'outage' && age() > 82 && age() < 82 + outageSeconds) return 0;
    const fade = scenario === 'full' ? 1670 : 80;
    if (['full', 'slowdown'].includes(scenario) && age() > fade && age() < fade + 170) return 96;
    return 4400;
  }
  try {
    const path = join(seed, 'lab.json');
    const deadline = clock() + 90;
    while (!existsSync(path)) {
      assert(engine.exitCode == null && clock() < deadline, 'Browser lab did not start');
      await wait(50);
    }
    const { core, token, magnets, peer } = JSON.parse(readFileSync(path, 'utf8'));
    for (const file of files) relays.set(file, await relay(peer, () => rate(file), sockets));
    const local = (file, body) => ({ ...body, magnet: magnets[file], fileIndex: handoff ? null : 0,
      peers: ['127.0.0.1:' + relays.get(file).address().port] });
    async function api(path, method = 'GET', body) {
      const result = await fetch(core + path, { method, body: JSON.stringify(body),
        headers: { Authorization: 'Bearer ' + token, 'Content-Type': 'application/json' } });
      assert(result.ok, path + ' failed with ' + result.status);
      if (result.status !== 204) return result.json();
    }
    const cache = await api('/v1/cache');
    assert.equal(cache.maxBytes, 1024 * mib);
    if (resuming || restarting || ['stale', 'recovered', 'fallback'].includes(scenario)) {
      const resumeSeconds = resuming ? Math.floor((start - 30) / 10) * 10 : 0;
      const initial = await api('/v1/sessions', 'POST', local(primary, { mediaKey: key, resumeSeconds, hevc: false }));
      const session = '/v1/sessions/' + initial.id;
      const limit = clock() + 45;
      while (true) {
        const status = await api(session);
        assert(status.phase !== 'failed' && clock() < limit, 'Could not warm the test source');
        if (status.remux?.readyAheadSeconds > (resuming ? 70 : 1)) break;
        await wait(50);
      }
      if (resuming) {
        const segment = await fetch(core + session + '/hls/' + (resumeSeconds / 10) + '.m4s?token=' + token);
        assert(segment.ok);
        await segment.arrayBuffer();
        await api(session + '/heartbeat', 'POST', { positionSeconds: start, playing: true });
      }
      await api(session, 'DELETE');
      if (scenario === 'resume') {
        // Wait past the handoff grace and verify scratch space was reclaimed.
        const until = clock() + 60;
        await wait(16000);
        while ((await api('/v1/cache')).usedBytes > 96 * mib) {
          assert(clock() < until, 'Scratch space was not released');
          await wait(500);
        }
      }
    }

    const quality = (file) => file === compact ? '720p' : '1080p';
    const seeders = (file) => file === compact ? 2 : file === primary ? 100 : 30;
    const streams = files.map((file) => ({
      name: 'Local ' + quality(file), title: file + '\n👤 ' + seeders(file) + ' 💾 1.5 GB',
      infoHash: magnets[file].split(':').at(-1), fileIdx: handoff ? undefined : 0,
      behaviorHints: { filename: file, videoSize: statSync(join(root, file)).size },
    }));
    const saved = { ...streams[0], filename: primary, quality: quality(primary),
      sizeBytes: streams[0].behaviorHints.videoSize, trackers: [], seeders: seeders(primary) };
    page.on('pageerror', (e) => errors.push(e.message));
    await page.exposeFunction('mediaEvent', (type, position, aheadSeconds, quality) => {
      if (type === 'ended') episodeEnds.push({ position, ...quality });
      if (handoff && type === 'ended' && !firstEnd) {
        firstEnd = clock();
        return;
      }
      if (firstEnd && transitionSeconds == null) {
        if (type === 'playing' && position < 10) {
          nextStart = clock();
          transitionSeconds = nextStart - firstEnd;
          console.error(`${scenario} advanced in ${transitionSeconds.toFixed(3)}s`);
        }
        return;
      }
      if (type === 'frame') first ??= clock();
      if (type === 'waiting' && first && !stalled) {
        stalled = { at: position, since: clock(), aheadSeconds };
        console.error(`${scenario} waiting at ${position.toFixed(3)}s with ${aheadSeconds.toFixed(3)}s buffered`);
      }
      if (type === 'playing' && stalled) {
        waits.push({ at: stalled.at, seconds: clock() - stalled.since,
          aheadSeconds: stalled.aheadSeconds, resumedAt: position });
        stalled = null;
      }
      if (type === 'ended') ended = true;
    });
    await page.addInitScript(({ key, saved, start, duration, restarting, scenario, audio }) => {
      if (!audio) localStorage.setItem('cubo.sources.v1', JSON.stringify({ [key]: saved }));
      if (['audio-fallback', 'audio-convert', 'audio-missing', 'audio-race'].includes(scenario)) {
        localStorage.setItem('cubo.audio.default.v1', 'dub');
      }
      if (scenario === 'audio-convert') {
        const supports = MediaSource.isTypeSupported.bind(MediaSource);
        MediaSource.isTypeSupported = (type) => !type.includes('hvc1') && supports(type);
      }
      // In the restart case a different device finished the episode
      // after this browser saved a lower-quality in-progress release.
      localStorage.setItem('cubo.playhead', JSON.stringify({ [key]: {
        positionSeconds: restarting ? 240 : start, durationSeconds: duration,
        updatedAt: Date.now() - (restarting ? 60000 : 0), infoHash: saved.infoHash,
      } }));
      const seen = new WeakSet();
      for (const name of ['loadstart', 'waiting', 'playing', 'ended']) {
        document.addEventListener(name, ({ target: v }) => {
          if (!(v instanceof HTMLVideoElement)) return;
          if (!seen.has(v)) {
            seen.add(v);
            v.requestVideoFrameCallback(() => window.mediaEvent('frame', v.currentTime));
          }
          if (name === 'ended') {
            const q = v.getVideoPlaybackQuality();
            return window.mediaEvent(name, v.currentTime, null, { frames: q.totalVideoFrames, dropped: q.droppedVideoFrames });
          }
          if (name !== 'waiting') return window.mediaEvent(name, v.currentTime);
          if (v.paused) return;
          const ranges = v.buffered;
          let ahead = 0;
          for (let i = 0; i < ranges.length; i++) {
            if (ranges.start(i) <= v.currentTime && v.currentTime <= ranges.end(i)) {
              ahead = ranges.end(i) - v.currentTime;
              break;
            }
          }
          window.mediaEvent(name, v.currentTime, ahead);
        }, true);
      }
    }, { key, saved, start, duration, restarting, scenario, audio });
    await page.route('**/*', async (route) => {
      const req = route.request();
      const { origin, pathname: p, hostname } = new URL(req.url());
      if (returning && hostname === 'image.tmdb.org') return route.fulfill({ contentType: 'image/svg+xml',
        body: '<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8"/></svg>' });
      if (origin !== core) return route.abort();
      if (p === '/' || p === '/watch/tv/123456' || p.startsWith('/assets/')) {
        const file = p.startsWith('/assets/') ? p.slice(1) : 'index.html';
        return route.fulfill({ path: fileURLToPath(new URL(file, dist)) });
      }
      if (p === '/api/tmdb/tv/123456') return route.fulfill({ json: {
        id: 123456, name: 'Lab', original_language: audio ? 'ja' : 'en', first_air_date: '2019-01-01', genres: [],
        external_ids: { imdb_id: 'tt90123456' }, seasons: [{ season_number: 1, episode_count: handoff ? 3 : 2 }],
        number_of_seasons: 1, status: 'Ended',
      } });
      if (p.startsWith('/api/tmdb/tv/123456/season/')) return route.fulfill({ json: {
        episodes: (handoff ? [2, 3] : [2]).map((number) => ({
          episode_number: number, season_number: 1, name: 'Test ' + number, air_date: episodeDate,
        })),
      } });
      if (p.startsWith('/api/torrentio/')) {
        // The alternative arrives after a 33.8s startup wait has cleared.
        if (scenario === 'recovered') await wait(45000);
        if (handoff && decodeURIComponent(p).endsWith(':3.json')) {
          return route.fulfill({ json: { streams: [{ ...streams[0], title: following,
            behaviorHints: { ...streams[0].behaviorHints, filename: following } }] } });
        }
        return route.fulfill({ json: { streams } });
      }
      if (scenario === 'audio-captions' && p.startsWith('/api/subtitle')) {
        return route.fulfill(externalCaptionResponse(req.url()));
      }
      if (p.startsWith('/api/')) return route.fulfill({ json: { subtitles: [], results: [] } });
      if (p === '/v1/client-log') {
        const { event, data } = req.postDataJSON();
        if (event === 'stream_selected') selected.push(audio ? data : data.filename);
        if (event === 'playback_stall') console.error(scenario, event, JSON.stringify(data));
        if (event === 'session_error' || event === 'playback_stall') errors.push(event);
        return route.fulfill({ status: 204 });
      }
      if (req.method() === 'POST' && (p === '/v1/sessions' || p === '/v1/prefetch')) {
        const body = req.postDataJSON();
        const file = files.find((f) => body.magnet.split('&')[0] === magnets[f]);
        assert(file, 'Unknown local fixture');
        if (scenario === 'audio-race' && file !== primary) await wait(750);
        const response = await route.fetch({ postData: local(file, body) });
        if (scenario === 'audio-cancel' && p === '/v1/sessions' && file !== primary) await pendingSwitch;
        if (returning) returnRequests.push({ path: p, file, at: body.resumeSeconds });
        if (body.nextForSession) prefetch.push(response.status());
        if (handoff && p === '/v1/sessions' && response.ok()) lastSession = (await response.json()).id;
        return route.fulfill({ response });
      }
      if (p.endsWith('.m4s') && scenario === 'recovered' && !held) {
        held = true;
        await wait(33800);
      }
      if (p.startsWith('/v1/sessions/') || p === '/v1/health' || p.startsWith('/v1/library') || p === '/v1/cache') {
        return route.continue();
      }
      return route.fulfill({ status: 404, json: {} });
    });
    const watch = '/watch/tv/123456?season=1&episode=2';
    if (returning || restarting) {
      await api('/v1/library/progress', 'POST', {
        key, mediaId: 123456, mediaType: 'tv', title: 'Lab', imdbId: 'tt90123456',
        season: 1, episode: 2, positionSeconds: restarting ? duration : start, durationSeconds: duration,
        watchHref: watch, detailHref: '/tv/123456', backdropPath: '/lab.jpg', posterPath: '/lab.jpg',
      });
    }
    if (returning) {
      const [warm] = await Promise.all([
        page.waitForResponse(core + '/v1/prefetch', { timeout: 10000 }),
        page.goto(core + '/', { waitUntil: 'domcontentloaded' }),
      ]);
      assert.equal(warm.status(), 202, 'Core did not accept the Home warm-up');
      // Stay on Home past the session handoff and prefetch peer grace.
      await wait(24000);
    }
    opened = clock();
    let logAt = opened + 60;
    let frames, dropped;
    if (returning) await page.getByRole('link', { name: /^Continue Lab/ }).click({ timeout: 5000 });
    else await page.goto(core + watch, { waitUntil: 'domcontentloaded' });
    if (audio) {
      await checkAudio(page, scenario, selected, releaseSwitch);
      assert.deepEqual(errors, []);
      assert((await api('/v1/cache')).usedBytes <= 1024 * mib);
      return;
    }
    const startupLimit = scenario === 'paced' || handoff ? 130 : 90;
    // Finish measuring recoverable stalls. They still fail the test below.
    while (!ended && age() < seconds && !errors.some((error) => error !== 'playback_stall')
      && clock() - opened < seconds + startupLimit) {
      await wait(500);
      const video = await page.evaluate(() => {
        const player = document.querySelector('video');
        if (!player) return;
        const quality = player.getVideoPlaybackQuality();
        return [player.currentTime, quality.totalVideoFrames, quality.droppedVideoFrames];
      });
      if (video) [lastPosition, frames, dropped] = video;
      peak = Math.max(peak, (await api('/v1/cache')).usedBytes);
      if (clock() >= logAt) {
        console.error(`${scenario} at ${lastPosition.toFixed(1)}s, ${waits.length} waits, peak downloads ${(peak / mib).toFixed(1)} MiB`);
        logAt += 60;
      }
    }
    console.log(JSON.stringify({ scenario, firstFrameSeconds: first ? first - opened : null,
      position: lastPosition, selected, waits, transitionSeconds, prefetch, returnRequests: returning ? returnRequests : undefined,
      peakDownloadMiB: peak / mib, ended, episodeEnds, frames, dropped, errors }));
    assert.deepEqual(errors, []);
    assert(first && !stalled, 'Playback never started or failed to recover');
    assert(peak > 0 && peak < 1024 * mib, 'Downloads escaped the test budget');
    if (handoff) {
      assert(prefetch.includes(202), 'Next episode was never warmed');
      if (!season && !today) assert(prefetch.includes(204), 'Expected a deferred warm-up on the slow link');
      assert(transitionSeconds < 8 && (lastPosition >= 90 || ended), 'Next episode did not play smoothly through the recap');
    } else {
      assert(lastPosition - start >= seconds - 8 || ended, 'Playback did not advance');
    }
    if (long.includes(scenario)) {
      assert(ended && episodeEnds.length === (season ? 2 : 1), 'Playback ended early');
      assert(episodeEnds.every((e) => e.position >= duration - 1 && e.frames > 0), 'Expected full episode playback');
    }
    if (returning) {
      assert.deepEqual(returnRequests, [
        { path: '/v1/prefetch', file: primary, at: start },
        { path: '/v1/sessions', file: primary, at: start },
      ]);
      assert(first - opened < 5, 'Waited for the quality upgrade despite cached video');
    }
    if (scenario === 'resume') assert(first - opened < 10, 'Waited on the network to resume');
    if (restarting) assert(lastPosition < 15, 'Ignored newer completion on Core');
    if (scenario === 'stale') assert(first - opened < 20, 'Stale source cancelled the backup');
    if (scenario === 'recovered') assert(held && first - opened >= 33, 'Missing delayed segment');
    if (scenario === 'fallback') {
      assert.deepEqual(selected, [primary, backup]);
      const interruptions = waits.filter((w) => w.seconds >= 0.25);
      assert.equal(interruptions.length, 1);
      const [handoff] = interruptions;
      assert(handoff.seconds < 8 && Math.abs(handoff.at - handoff.resumedAt) < 1);
    } else {
      assert.deepEqual(selected, handoff ? [pack, following] : [restarting || scenario === 'stale' ? backup : primary]);
      assert(!waits.some((w) => w.seconds >= 0.25), 'Unexpected interruption');
    }
    if (handoff) {
      // After the 15 s handoff grace a 10 s sweep releases temporary
      // slots. Poll the running Core, since process exit also frees them.
      assert(lastSession);
      await page.close();
      await api('/v1/sessions/' + encodeURIComponent(lastSession), 'DELETE');
      const closed = clock();
      let bytes = (await api('/v1/cache')).usedBytes;
      const durable = 193 * mib; // 192 MiB plus filesystem allocation rounding
      while (bytes > durable && clock() - closed < 40) {
        await wait(500);
        bytes = (await api('/v1/cache')).usedBytes;
      }
      console.error(`${scenario} retained ${(bytes / mib).toFixed(1)} MiB after ${(clock() - closed).toFixed(1)}s`);
      assert(bytes <= durable, 'Temporary episode data was not released');
    }
  } finally {
    releaseSwitch();
    if (!page.isClosed()) await page.close();
    for (const server of relays.values()) server.close();
    for (const socket of sockets) socket.destroy();
    engine.kill();
    await exited;
    rmSync(dir, { recursive: true, force: true });
  }
}

let browser;
try {
  const binary = testBinary();
  for (const file of new Set(cases.flatMap((s) => scenarios[s]))) fixture(file);
  browser = await chromium.launch({
    ...process.env.CHROME_BIN ? { executablePath: process.env.CHROME_BIN } : { channel: 'chrome' },
    args: ['--autoplay-policy=no-user-gesture-required', '--disable-background-timer-throttling'],
  });
  for (const scenario of cases) await run(browser, binary, scenario);
} finally {
  await browser?.close();
  rmSync(root, { recursive: true, force: true });
}
