// Read a real, pending signed workflow from an active session. The only
// commands exercised in the guest are navigation and retrieval.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import test from 'node:test';
import { REPO_ROOT } from './lib/env.mjs';
import { startHost } from './lib/host_process.mjs';
import { chat, guest, sessionList } from './lib/plugin_frames.mjs';
import { signedPackages } from './lib/signed_packages.mjs';

const { chromium } = createRequire(join(REPO_ROOT, 'apps/web/package.json'))('playwright-core');
const web = process.env.AGISTACK_WEB_DIST ?? join(REPO_ROOT, 'apps/web/dist');

test('signed workflow navigation keeps the same session, checks available destinations and never decides a gate', {
  timeout: 600000,
}, async t => {
  const kit = signedPackages();
  let host, browser;
  t.after(async () => {
    await browser?.close();
    await host?.stop();
    kit.cleanup();
  });
  host = await startHost({ ...kit.options, extraArgs: ['--web-dist', web] });
  await kit.install(host, ['agent-runtime', 'workflows', 'orchestration', 'subagent-team']);
  const sid = 'automation-records';
  await host.createSession({ session_id: sid, title: 'Review records' });
  const base = '/api/v1/p/agistack.workflows/workflows';
  const post = (path, json) => host.json('POST', path, { json });
  await post(base, { id: 'release', name: 'Review changes', steps: [
    { kind: 'approval_gate', id: 'review', prompt: 'Release this build?' },
  ] });
  const run = await post(base + '/release/run', { session_id: sid });
  assert.equal(run.status, 'awaiting_approval');

  browser = await chromium.launch({ headless: true, ...(process.env.CHROME_BIN
    ? { executablePath: process.env.CHROME_BIN } : { channel: 'chrome' }) });
  const page = await browser.newPage({ viewport: { width: 1500, height: 980 }, locale: 'en-US' });
  page.setDefaultTimeout(15000);
  const origin = new URL(host.url).origin;
  const writes = [];
  await page.route('**/*', route => {
    const request = route.request(), url = new URL(request.url());
    if (url.origin !== origin) return route.abort();
    if (/^\/api\/v1\/p\/agistack\.(workflows|orchestration|subagent-team|cloud-edge)\//.test(url.pathname)
        && request.method() !== 'GET') writes.push(url.pathname);
    return route.continue({ headers: { ...request.headers(), ...host.authHeaders() } });
  });
  await page.goto(host.url);
  await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
  await sessionList(page).getByTestId('session-item-' + sid).locator('.session-item-hit').click();
  await chat(page).locator('[data-session-id="' + sid + '"]').first().waitFor();
  await page.getByTestId('nav-view-agistack.orchestration:schedules').click();
  const workflowsTab = page.getByRole('tab', { name: 'Workflows', exact: true });
  await workflowsTab.click();
  await page.waitForURL(url => url.hash === '#/automations/workflows');
  assert.equal(await page.getByTestId('nav-view-host:workflows').count(), 0);
  const flow = guest(page, 'agistack.workflows', 'orchestration.workflows');
  const record = flow.locator('.worktree-row').filter({ hasText: run.run_id });
  await record.getByRole('button', { name: 'Review', exact: true }).click();
  const review = flow.locator('.workflow-trace').filter({ hasText: 'Release this build?' });
  await review.getByRole('button', { name: 'Approve', exact: true }).waitFor();
  assert.equal(await flow.getByLabel('Workflow run ID').isVisible(), false);
  const summary = flow.getByText('Records in this session', { exact: true });
  await summary.click();
  assert.equal(await flow.getByRole('button', { name: 'Remote tasks' }).count(), 0);
  await flow.getByRole('button', { name: 'Team tasks' }).waitFor();
  const [jobs] = await Promise.all([
    page.waitForResponse(response => {
      const url = new URL(response.url());
      return url.pathname === '/api/v1/p/agistack.orchestration/jobs' &&
        !url.searchParams.has('view') && url.searchParams.get('session_id') === sid;
    }),
    flow.getByRole('button', { name: 'Background jobs' }).click(),
  ]);
  assert.equal(jobs.status(), 200);
  await page.waitForURL(url => url.hash === '#/automations/schedules/jobs');
  const schedules = guest(page, 'agistack.orchestration');
  await schedules.getByRole('tab', { name: 'Background Jobs', selected: true }).waitFor();
  const [restored] = await Promise.all([
    page.waitForResponse(response => {
      const url = new URL(response.url());
      return response.request().method() === 'GET' && url.pathname === base &&
        url.searchParams.get('session_id') === sid && url.searchParams.get('run_id') === run.run_id;
    }),
    page.goBack(),
  ]);
  assert.equal(restored.status(), 200);
  await page.getByRole('tab', { name: 'Workflows', exact: true, selected: true }).waitFor();
  await page.waitForURL(url => url.hash === '#/automations/workflows');
  await review.getByRole('button', { name: 'Approve', exact: true }).waitFor();
  assert.ok((await review.innerText()).includes(run.run_id));
  assert.deepEqual(writes, []);
  const current = await host.json('GET', base + '?' + new URLSearchParams({ session_id: sid, run_id: run.run_id }));
  assert.equal(current.status, 'awaiting_approval');
});
