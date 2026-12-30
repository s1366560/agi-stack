import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { createRequire } from 'node:module';

const require = createRequire(import.meta.url);
const wb = require('../dist/windowBounds.js');

test('sanitizeWindowBounds preserves valid on-screen bounds and resets off-screen positions', () => {
  const displays = [{ x: 0, y: 0, width: 1920, height: 1080 }];
  const valid = wb.sanitizeWindowBounds(
    { x: 100, y: 80, width: 1200, height: 800, isMaximized: false },
    displays,
  );
  assert.deepEqual(valid, { x: 100, y: 80, width: 1200, height: 800, isMaximized: false });

  // Disconnected secondary monitor off to the right -> drops x/y so OS centers on visible screen.
  const offscreen = wb.sanitizeWindowBounds(
    { x: 3200, y: 120, width: 1100, height: 700, isMaximized: true },
    displays,
  );
  assert.deepEqual(offscreen, { width: 1100, height: 700, isMaximized: true });

  // Undersized dimensions clamp to minimum bounds.
  const tiny = wb.sanitizeWindowBounds({ width: 300, height: 200 }, displays);
  assert.equal(tiny.width, wb.MIN_WINDOW_WIDTH);
  assert.equal(tiny.height, wb.MIN_WINDOW_HEIGHT);
});

test('window bounds and one-time resident notice persist cleanly in dataDir', (t) => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'agistack-wb-'));
  t.after(() => fs.rmSync(dir, { recursive: true, force: true }));
  const displays = [{ x: 0, y: 0, width: 1920, height: 1080 }];

  wb.saveWindowBounds(dir, { x: 40, y: 60, width: 1440, height: 900, isMaximized: false });
  assert.deepEqual(wb.loadWindowBounds(dir, displays), {
    x: 40,
    y: 60,
    width: 1440,
    height: 900,
    isMaximized: false,
  });

  assert.equal(wb.shouldShowResidentNotice(dir), true);
  wb.markResidentNoticeShown(dir);
  assert.equal(wb.shouldShowResidentNotice(dir), false);
});

test('buildStartupSplashDataUrl reflects theme and locale without external network refs', () => {
  const zhDark = decodeURIComponent(wb.buildStartupSplashDataUrl(true, true));
  assert.ok(zhDark.includes('#212121'));
  assert.ok(zhDark.includes('正在启动 AGI Stack'));
  assert.ok(!zhDark.includes('http://') && !zhDark.includes('https://'));

  const enLight = decodeURIComponent(wb.buildStartupSplashDataUrl(false, false));
  assert.ok(enLight.includes('#ffffff'));
  assert.ok(enLight.includes('Starting AGI Stack'));
});
