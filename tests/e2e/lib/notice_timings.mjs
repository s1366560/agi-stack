import { guest } from './plugin_frames.mjs';
// AGISTACK_NOTICE_SAMPLES=5 node --test tests/e2e/plugin_notifications.mjs
// The signed example plugin supplies two read-only records at every launch.
import assert from 'node:assert/strict';
import { writeFile } from 'node:fs/promises';
import { join } from 'node:path';

async function clickToFrame(page, button, selector) {
  await button.evaluate((node, target) => {
    window.noticeElapsed = undefined;
    node.addEventListener('click', () => {
      const start = performance.now();
      function frame() {
        if (document.querySelector(target)?.getClientRects().length) window.noticeElapsed = performance.now() - start;
        else requestAnimationFrame(frame);
      }
      requestAnimationFrame(frame);
    }, { capture: true, once: true });
  }, selector);
  await button.click();
  await page.waitForFunction(() => Number.isFinite(window.noticeElapsed));
  return page.evaluate(() => window.noticeElapsed);
}

// Measure the first rendered badge after the real pending GET. Startup includes
// host and client launch, automatic Cloud login and the initial page load.
function firstBadge(page, start) {
  return page.waitForFunction((started) => {
    if (!document.querySelector('.host-bell-dot')?.getClientRects().length) return;
    const read = performance.getEntriesByType('resource').find((entry) =>
      entry.name.endsWith('/api/v1/p/example.pending/pending') && entry.responseEnd > 0);
    if (read) return { restartToBadge: Date.now() - started, responseToBadge: performance.now() - read.responseEnd };
  }, start).then((result) => result.jsonValue());
}

export async function sampleNotices(t, run, count) {
  assert.ok(Number.isInteger(count) && count > 0);
  const samples = [];
  let output;
  for (let i = 0; i < count; i++) {
    await run(async (page, _, dir, _native, startup) => {
      const button = '.host-notifications article .notice-row button';
      // Mount the signed view so it can receive open_record. Until then the
      // host offers a navigation action only.
      const nav = page.getByTestId('nav-view-example.pending:review');
      const more = page.locator('.more-views-toggle[aria-expanded=false]');
      if (!await nav.count() && await more.count()) await more.click();
      await nav.click();
      const outputView = guest(page, 'example.pending').getByTestId('pending-opened');
      await outputView.waitFor();
      const selected = outputView.filter({hasText:'opaque-42@3'});
      const bellToPanel = await clickToFrame(page, page.locator('.host-bell:visible').first(), button);
      assert.equal(await page.locator(button).count(), 2);
      const record = page.locator('.host-notifications .notice-row').filter({hasText:/42/})
        .getByRole('button', { name: /View record|查看记录/ });
      await record.waitFor();
      const start = await page.evaluate(()=>performance.timeOrigin+performance.now());
      await record.click();
      await selected.waitFor();
      const actionToRecord = await selected.evaluate(()=>
        new Promise(resolve=>requestAnimationFrame(()=>resolve(performance.timeOrigin+performance.now())))) - start;
      samples.push({ ...startup, bellToPanel, actionToRecord });
      output = dir && join(dir, 'notification-timings.json');
    }, firstBadge);
  }
  const metrics = {};
  for (const key of Object.keys(samples[0])) {
    const times = samples.map(row => Number(row[key].toFixed(1)));
    const sorted = [...times].sort((a, b) => a - b);
    const median = (sorted[Math.floor((count - 1) / 2)] + sorted[Math.floor(count / 2)]) / 2;
    metrics[key] = { times, median, p95: sorted[Math.ceil(count * 0.95) - 1] };
  }
  const report = { unit: 'ms', count, metrics };
  t.diagnostic(JSON.stringify(report));
  if (output) await writeFile(output, JSON.stringify(report, null, 2) + '\n');
}
