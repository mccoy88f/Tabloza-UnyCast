import assert from 'node:assert/strict';
import test from 'node:test';
import { airplayPairStart, discover, mirror, options, play, probeMedia, watch } from '@tabloza/unycast';

test('exports the public ESM API', () => {
  for (const method of [airplayPairStart, discover, mirror, options, play, probeMedia, watch]) {
    assert.equal(typeof method, 'function');
  }
});
