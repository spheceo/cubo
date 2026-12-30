// Exercise real pointer hit testing in the built app. All requests are
// intercepted, including the deletion. No running Core or user data is used.
import assert from 'node:assert/strict';
import { fileURLToPath } from 'node:url';
import { chromium } from 'playwright-core';

const dist = new URL('../apps/web/dist/', import.meta.url);
const origin = 'https://core.test';
const browser = await chromium.launch(
  process.env.CHROME_BIN ? { executablePath: process.env.CHROME_BIN } : { channel: 'chrome' },
);

async function checkClear(viewport) {
  const page = await browser.newPage({ viewport, serviceWorkers: 'block' });
  page.setDefaultTimeout(6_000);
  let deletes = 0;
  const cache = {
    directory: '/downloads', defaultDirectory: '/downloads', maxBytes: 10 * 1024 ** 3,
    usedBytes: 10 * 1024, itemCount: 1, entries: [{ infoHash: 'fixture', title: 'Example' }],
  };
  await page.route('**/*', (route) => {
    const request = route.request();
    const url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    if (url.pathname === '/legal' || url.pathname.startsWith('/assets/')) {
      const file = url.pathname === '/legal' ? 'index.html' : url.pathname.slice(1);
      return route.fulfill({ path: fileURLToPath(new URL(file, dist)) });
    }
    if (url.pathname === '/v1/health') {
      return route.fulfill({ json: { name: 'cubo-core', sessionToken: 'fixture' } });
    }
    if (url.pathname === '/v1/library') {
      return route.fulfill({ json: { history: [], watchLater: [], analytics: {} } });
    }
    if (url.pathname !== '/v1/cache') return route.fulfill({ status: 404 });
    if (request.method() === 'GET') return route.fulfill({ json: cache });
    if (request.method() !== 'DELETE') return route.fulfill({ status: 405 });
    deletes++;
    if (deletes === 1) return route.fulfill({ status: 500, json: { error: 'Test failure' } });
    Object.assign(cache, { usedBytes: 0, itemCount: 0, entries: [] });
    return route.fulfill({ status: 204 });
  });

  await page.goto(origin + '/legal');
  await page.getByRole('button', { name: 'Core', exact: true }).click();
  const playback = page.getByRole('tab', { name: 'Playback' });
  await playback.click();
  const original = page.getByRole('button', { name: /^Original language/ });
  const english = page.getByRole('button', { name: /^English/ });
  assert.equal(await original.getAttribute('aria-pressed'), 'true');
  await english.click();
  await page.getByRole('button', { name: 'Close', exact: true }).click();
  await page.reload();
  await page.getByRole('button', { name: 'Core', exact: true }).click();
  await playback.click();
  assert.equal(await english.getAttribute('aria-pressed'), 'true');
  await original.click();
  assert.equal(await original.getAttribute('aria-pressed'), 'true');
  await page.getByRole('tab', { name: 'Content cache' }).click();
  const panel = page.getByRole('tabpanel');
  const open = panel.getByRole('button', { name: 'Clear cache' });
  const dialog = page.getByRole('alertdialog');
  const confirm = dialog.getByRole('button', { name: 'Clear cache' });
  await panel.getByText('10 KB', { exact: true }).waitFor();
  await open.click();
  await dialog.getByRole('button', { name: 'Cancel' }).click();
  await open.click();
  await page.keyboard.press('Escape');
  await dialog.waitFor({ state: 'detached' });
  assert.equal(deletes, 0);

  await open.click();
  await confirm.click();
  await panel.getByText('Test failure').waitFor();
  await open.click();
  await confirm.click();
  await panel.getByText('Cache is empty').waitFor();
  assert.equal(deletes, 2);
  assert.ok(await open.isDisabled());
  assert.equal(await panel.getByRole('alert').count(), 0);
  assert.equal(await panel.getByRole('button', { name: 'Cache storage limit' }).innerText(), '10 GB');
  await page.close();
}

try {
  await checkClear({ width: 1280, height: 800 });
  await checkClear({ width: 375, height: 667 });
  console.log('Cache confirmation, cancellation, error recovery and clearing passed.');
} finally {
  await browser.close();
}
