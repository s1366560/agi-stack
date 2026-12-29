// Standalone public installation smoke test without invoking the model.
import assert from 'node:assert/strict';
import { mkdtempSync, realpathSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { startBackgroundDesktop } from './background_desktop.mjs';

test('install the published CUA release from a clean Desktop profile', { timeout: 900000 }, async (t) => {
  assert.ok(process.env.AGISTACK_CUA_PUBLIC_VERSION);
  const root = mkdtempSync(join(realpathSync(tmpdir()), 'cua-public-'));
  try {
    await startBackgroundDesktop(t, root);
  } finally {
    t.after(() => rmSync(root, { recursive: true, force: true, maxRetries: 6 }));
  }
});
