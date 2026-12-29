import { strict as assert } from 'node:assert';
import { test } from 'node:test';
import { formatBytes } from './format';

test('Core and Library distinguish small cache entries from an empty cache', () => {
  assert.equal(formatBytes(0), '0 B');
  assert.equal(formatBytes(512), '512 B');
  assert.equal(formatBytes(10 * 1024), '10 KB');
  assert.equal(formatBytes(8 * 1024 ** 2), '8 MB');
  assert.equal(formatBytes(5_800_000_000), '5.4 GB');
});
