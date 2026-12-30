// Exercise the built Home page in a different time zone from Core. Every
// request is intercepted. No real playback, account or library is involved.
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';

const dist = new URL('../apps/web/dist/', import.meta.url);
const origin = 'https://core.test';
const before = new Date('2026-12-30T07:45:00Z');
const after = new Date('2026-12-30T08:03:00Z');
const browser = await chromium.launch(
  process.env.CHROME_BIN ? { executablePath: process.env.CHROME_BIN } : { channel: 'chrome' },
);

function show(id, name, imdb, next) {
  const episode = (number, date) => ({ season_number: 3, episode_number: number, air_date: date, id: number });
  return {
    id, name, first_air_date: '2024-12-01', overview: 'An isolated town faces a mystery.',
    genres: [{ id: 18, name: 'Drama' }], genre_ids: [18], vote_average: 8,
    original_language: 'en', external_ids: { imdb_id: imdb },
    seasons: [{ season_number: 3, episode_count: 10, name: 'Season 3' }],
    number_of_seasons: 3, backdrop_path: `/test-${id}.jpg`, poster_path: `/test-${id}.jpg`,
    last_episode_to_air: episode(next ? 5 : 10, '2026-12-23'),
    next_episode_to_air: next ? episode(6, '2026-12-30') : null,
  };
}
const game = show(1, 'Game Night', 'tt31812476', true);
const second = show(2, 'Second Show', 'tt0000002', true);
const drama = show(3, 'North Shore', 'tt0000003', false);
const pick = show(4, 'Dark Matter', 'tt0000004', false);
const similar = show(5, 'Paradise', 'tt0000005', false);
const fallback = show(6, 'Severance', 'tt0000006', false);
fallback.overview = 'Unexpected colleagues working at an office.';
const catalog = [game, second, drama, pick, similar, fallback];

// A wide backdrop alone cannot fill a poster card. Include the inverse,
// missing artwork, and a valid-looking path whose download fails.
const wideOnly = { ...drama, id: 71, name: 'So You Think', first_air_date: '1976-01-01', poster_path: null };
const noArt = { ...wideOnly, id: 72, name: 'No Artwork', backdrop_path: null };
const broken = { ...wideOnly, id: 73, name: 'Broken Artwork', poster_path: '/missing.jpg', backdrop_path: '/missing.jpg' };
const posterOnly = { ...wideOnly, id: 74, name: 'Poster Only', poster_path: '/poster.jpg', backdrop_path: null };
const artwork = [wideOnly, noArt, broken, posterOnly];

function watched(show, progress = 1, episode = 5) {
  return {
    key: `tv:${show.id}:3:${episode}`, mediaType: 'tv', mediaId: show.id, title: show.name,
    imdbId: show.external_ids.imdb_id, backdropPath: show.backdrop_path, season: 3, episode,
    durationSeconds: 2400, positionSeconds: 2400 * progress, progress, completed: progress === 1,
    watchHref: `/watch/tv/${show.id}?season=3&episode=${episode}`, detailHref: `/tv/${show.id}`,
    lastWatchedAt: before.getTime() - show.id * 60_000,
  };
}

async function exercise(viewport) {
  const page = await browser.newPage({ viewport, timezoneId: 'Pacific/Honolulu', hasTouch: true, serviceWorkers: 'block' });
  page.setDefaultTimeout(6000);
  const errors = [];
  page.on('pageerror', (err) => errors.push(err.message));
  const history = [watched(game, 0.93), watched(second), { ...watched(drama, 0.55), logoPath: '/missing.jpg' }, watched(game, 0.94, 4),
    watched(noArt, 0.1), watched(broken, 0.1)];
  const saved = structuredClone(history);
  const watchLater = artwork.map((item) => ({ ...watched(item), posterPath: item.poster_path }));
  const library = { history, hiddenContinueWatching: [], analytics: { totalWatchSeconds: 5000, titlesStarted: 3, titlesCompleted: 2 }, watchLater };
  let playable = false;
  let rejectHide = false;
  let slow = false;
  const failHeroes = new Set();
  const failedHeroes = new Set();
  const mutations = [];
  const streams = [];
  await page.clock.install({ time: before });
  await page.route('**/*', (route) => {
    const request = route.request();
    const url = new URL(request.url());
    const path = url.pathname;
    const send = (json) => route.fulfill({ json });
    if (url.hostname === 'image.tmdb.org') {
      if (failHeroes.has(path)) {
        failedHeroes.add(path);
        return route.fulfill({ status: 200, contentType: 'image/jpeg', body: 'invalid image' });
      }
      if (path.endsWith('/missing.jpg')) return route.fulfill({ status: 404 });
      return route.fulfill({ contentType: 'image/svg+xml',
        body: '<svg xmlns="http://www.w3.org/2000/svg" width="8" height="8"><rect width="8" height="8"/></svg>' });
    }
    if (url.origin !== origin) return route.abort();
    if (request.resourceType() === 'document' || path.startsWith('/assets/')) {
      const file = path.startsWith('/assets/') ? path.slice(1) : 'index.html';
      return route.fulfill({ path: fileURLToPath(new URL(file, dist)) });
    }
    if (path === '/v1/health') return send({
      name: 'cubo-core', timeZone: 'Africa/Johannesburg', sessionToken: 'fixture', transcode: true,
    });
    if (path === '/v1/library') return send(library);
    if (path.startsWith('/v1/library/')) {
      mutations.push([request.method(), decodeURIComponent(path)]);
      if (rejectHide) return route.fulfill({ status: 500, json: { error: 'Storage unavailable' } });
      if (!path.startsWith('/v1/library/continue-watching/')) return route.fulfill({ status: 400 });
      const key = decodeURIComponent(path.split('/').at(-1)).split(':').slice(0, 2).join(':');
      library.hiddenContinueWatching = request.method() === 'DELETE'
        ? [...library.hiddenContinueWatching, key] : library.hiddenContinueWatching.filter((value) => value !== key);
      return send(library);
    }
    if (path.startsWith('/api/tmdb/search/')) return send({ results: path.endsWith('/tv') ? [noArt] : [] });
    if (path.startsWith('/api/tmdb/watch/providers/')) return send({ results: [{
      provider_id: 8, provider_name: 'Test Service', display_priorities: { US: 1 }, logo_path: '/service.jpg',
    }] });
    if (path.startsWith('/api/tmdb/discover/')) return send({ results: [...artwork, drama] });
    if (path.startsWith('/api/tmdb/trending/')) return send({ results: path.includes('/tv/')
      ? [...artwork, drama, fallback] : [wideOnly, noArt] });
    if (path.endsWith('/recommendations')) {
      if (slow) return new Promise((resolve) => setTimeout(resolve, 1800)).then(() => send({ results: [pick, similar, drama] }));
      return send({ results: [wideOnly, broken, pick, similar, drama] });
    }
    if (path.endsWith('/similar')) return send({ results: [pick] });
    const title = /^\/api\/tmdb\/tv\/(\d+)$/.exec(path);
    if (title) return send([...catalog, ...artwork].find((show) => show.id === Number(title[1])));
    if (path.endsWith('/season/3')) {
      const count = path.includes('/tv/1/') ? 2 : 1;
      const episodes = Array.from({ length: count + 1 }, (_, i) => ({
        season_number: 3, episode_number: i + 6, name: `Episode ${i + 6}`, id: i + 6,
        air_date: i < count ? '2026-12-30' : '2027-01-06',
      }));
      return send({ episodes });
    }
    if (path.startsWith('/api/torrentio/')) {
      streams.push(path);
      return send({ streams: playable && path.includes('tt31812476') ? [{
        name: '1080p', title: 'Example.S03E06.WEB.h264.1080p', infoHash: 'a'.repeat(40), fileIdx: 0,
        behaviorHints: { filename: 'Example.S03E06.mp4', videoSize: 500_000_000 },
      }] : [] });
    }
    if (path.startsWith('/api/tmdb/')) return send({ results: [] });
    return route.fulfill({ status: 404 });
  });

  try {
    await page.goto(origin);
    const hero = page.getByRole('region', { name: "Today's releases" });
    const continueLink = page.getByRole('link', { name: /^Continue North Shore/ });
    await hero.locator('[aria-live]').getByText('Episodes 6 & 7').waitFor();
    await hero.locator('[aria-live]').getByText(/Today at 10:00/).waitFor();
    await hero.locator('[aria-live]').getByText(/In 15 min/).waitFor();
    await continueLink.waitFor();
    await continueLink.getByRole('heading', { name: 'North Shore' }).waitFor();
    const savedRow = page.locator('section').filter({ has: page.getByRole('heading', { name: 'Watch Later' }) });
    await savedRow.getByRole('link', { name: 'Poster Only' }).scrollIntoViewIfNeeded();
    await page.locator('#series').scrollIntoViewIfNeeded();
    await page.locator('#series a[aria-label="Poster Only"]').waitFor();
    assert.equal(await page.getByText('No image found').count(), 0);
    assert.equal(await page.locator('#movies').count(), 0);
    await page.locator('a[aria-label*="Broken Artwork"]').first().waitFor({ state: 'detached' });
    assert.equal(await page.locator('a[aria-label*="No Artwork"], a[aria-label="So You Think"]').count(), 0);
    assert.equal(await savedRow.getByRole('link').count(), 1);
    await page.evaluate(() => window.scrollTo(0, 0));
    const resume = page.getByRole('link', { name: /^Continue Game Night/ });
    assert.match(await resume.getAttribute('href'), /season=3&episode=5/);
    await resume.getByText(/E6–7 · Today at 10:00 SAST/).waitFor();
    assert.equal(streams.some((path) => path.includes('tt31812476')), false);
    assert.equal(await hero.getByRole('link', { name: /^Play / }).count(), 0);
    assert.equal(await page.evaluate(() => document.documentElement.scrollWidth <= innerWidth), true);
    await hero.getByRole('button', { name: /Next show/ }).click();
    await hero.locator('[aria-live]').getByText('Scheduled today').waitFor();
    if (viewport.width < 500) {
      const cdp = await page.context().newCDPSession(page);
      const touch = (type, x) => cdp.send('Input.dispatchTouchEvent', {
        type, touchPoints: type === 'touchEnd' ? [] : [{ x, y: 165 }],
      });
      await touch('touchStart', 54);
      await touch('touchMove', 213);
      await touch('touchEnd', 280);
      await cdp.detach();
    } else {
      await hero.press('ArrowLeft');
    }
    await hero.getByRole('heading', { name: 'Game Night' }).waitFor();
    await hero.getByRole('button', { name: 'View episodes' }).click();
    const episodes = page.getByRole('dialog', { name: 'Episodes' });
    await episodes.waitFor();
    assert.equal(await episodes.locator('a[href*="episode=6"]').count(), 0);
    assert.equal(await episodes.getByText(/Today at 10:00/).count(), 2);
    await page.keyboard.press('Escape');
    await page.getByRole('dialog', { name: 'Episodes' }).waitFor({ state: 'hidden' });

    await page.clock.setSystemTime(after);
    await page.evaluate(() => document.dispatchEvent(new Event('visibilitychange')));
    await hero.locator('[aria-live]').getByText(/Just released/).waitFor();
    await hero.locator('[aria-live]').getByText(/Not playable yet/).waitFor();
    assert.equal(await hero.getByRole('link', { name: /^Play / }).count(), 0);
    await page.waitForFunction(() => !document.hidden);
    // Let the first empty source lookup settle before advancing its timer.
    await page.waitForTimeout(100);
    playable = true;
    await page.clock.fastForward(121_000);
    const play = hero.getByRole('link', { name: 'Play S3 E6' });
    await play.waitFor();
    assert.match(await play.getAttribute('href'), /season=3&episode=6/);
    await hero.locator('[aria-live]').getByText('Ready to watch', { exact: true }).waitFor();
    assert.match(await resume.getAttribute('href'), /season=3&episode=5/);

    const remove = continueLink.locator('..').getByRole('button', { name: 'Remove from Continue Watching' });
    await remove.click();
    const dialog = page.getByRole('alertdialog');
    await dialog.getByRole('button', { name: 'Cancel' }).click();
    assert.equal(mutations.length, 0);
    await remove.click();
    await dialog.getByRole('button', { name: 'Remove' }).click();
    await continueLink.waitFor({ state: 'hidden' });
    await page.getByRole('button', { name: 'Undo' }).click();
    await continueLink.waitFor();
    assert.deepEqual(mutations, ['DELETE', 'PUT'].map((method) => [method, '/v1/library/continue-watching/tv:3:3:5']));
    assert.deepEqual(library.history, saved);
    await page.getByRole('link', { name: 'Schedule', exact: true }).click();
    await page.locator('#schedule').getByText(/10:00 SAST/).filter({ visible: true }).first().waitFor();
    assert.equal(new URL(page.url()).hash, '#schedule');

    library.hiddenContinueWatching = ['tv:1', 'tv:2'];
    await page.goto(origin);
    await page.getByText('Picked for you', { exact: true }).waitFor();
    await page.getByRole('heading', { name: 'Because you watched Game Night' }).waitFor();
    assert.ok(['Dark Matter', 'Paradise'].includes(await page.locator('h1').first().innerText()));
    assert.equal(await hero.count(), 0);
    await continueLink.waitFor();
    // A failed hide must leave the last card visible and interactive.
    rejectHide = true;
    await remove.click();
    await dialog.getByRole('button', { name: 'Remove' }).click();
    await page.getByText(/Could not update Continue Watching/).waitFor();
    await continueLink.waitFor();
    rejectHide = false;
    await remove.click();
    await dialog.getByRole('button', { name: 'Remove' }).click();
    await continueLink.waitFor({ state: 'hidden' });
    await page.getByRole('button', { name: 'Undo' }).click();
    await continueLink.waitFor();
    // A delayed recommendation response can't block the rest of Home,
    // replace the fallback the viewer is reading, or take over its preview.
    slow = true;
    await page.reload();
    await continueLink.waitFor();
    await page.locator('h1').filter({ hasText: 'Severance' }).waitFor();
    await page.getByRole('heading', { name: 'Because you watched Game Night' }).waitFor();
    assert.equal(await page.locator('h1').first().innerText(), 'Severance');
    assert.equal(await page.getByText('Picked for you', { exact: true }).count(), 0);

    // Fail the only release and the held recommendation. Their smaller
    // images are still usable. Pick another hero without retrying either.
    slow = false;
    library.hiddenContinueWatching = ['tv:2'];
    failHeroes.add('/t/p/w1280/test-1.jpg');
    failHeroes.add('/t/p/w1280/test-4.jpg');
    await page.evaluate(() => localStorage.setItem('cubo.featured.v2', JSON.stringify({
      history: [], holds: { home: { key: 'tv:4', until: Number.MAX_SAFE_INTEGER } },
    })));
    await page.reload();
    await page.getByRole('heading', { level: 1, name: 'Paradise' }).waitFor();
    await resume.waitFor();
    assert.deepEqual(failedHeroes, failHeroes);
    assert.equal(await hero.count(), 0);

    // With no usable art, omit the section. Older valid posters must
    // fill empty slots before the Watch Later limit is applied.
    const extras = Array.from({ length: 8 }, (_, i) => ({
      ...watchLater.at(-1), key: `tv:${90 + i}`, mediaId: 90 + i, title: `Saved ${i}`,
    }));
    library.watchLater = [...watchLater, ...extras];
    await page.reload();
    await savedRow.scrollIntoViewIfNeeded();
    await savedRow.getByRole('link', { name: 'Saved 6' }).waitFor();
    assert.equal(await savedRow.getByRole('link').count(), 8);
    library.watchLater = watchLater.slice(0, 2);
    await page.reload();
    await resume.waitFor();
    assert.equal(await savedRow.count(), 0);

    await page.goto(`${origin}/tv-shows`);
    await page.locator('a[aria-label="Poster Only"]').scrollIntoViewIfNeeded();
    await page.getByRole('link', { name: 'Poster Only' }).waitFor();
    assert.equal(await page.getByText('No image found').count(), 0);
    await page.goto(`${origin}/services/8`);
    const ranked = page.getByRole('region', { name: 'Ranked' });
    await ranked.scrollIntoViewIfNeeded();
    await ranked.getByRole('link', { name: '1. Poster Only' }).waitFor();
    const recent = page.getByRole('region', { name: 'New on Test Service' });
    await recent.getByRole('link', { name: /^So You Think/ }).waitFor();
    assert.equal(await recent.getByRole('link', { name: /^Poster Only/ }).count(), 0);

    await page.goto(`${origin}/library`);
    await page.getByRole('link', { name: 'No Artwork', exact: true }).first().waitFor();
    await page.goto(`${origin}/search?q=No%20Artwork`);
    await page.getByRole('link', { name: 'No Artwork', exact: true }).waitFor();
    assert.deepEqual(library.history, saved);
    assert.deepEqual(errors, []);
    console.log(`Home passed at ${viewport.width}×${viewport.height}`);
  } catch (error) {
    console.error(errors, mutations, (await page.locator('body').innerText()).slice(0, 650));
    throw error;
  } finally {
    await page.close();
  }
}

try {
  await exercise({ width: 1366, height: 890 });
  await exercise({ width: 390, height: 844 });
} finally {
  await browser.close();
}
