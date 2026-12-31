import assert from 'node:assert/strict';
import { existsSync, writeFileSync, unlinkSync } from 'node:fs';
import { join } from 'node:path';
import { chat, sessionList } from '../lib/plugin_frames.mjs';
import { launchDesktop } from './electron.mjs';
import { waitUntil } from '../lib/env.mjs';

export async function reviewApplication(kit, sid, path) {
  const app = await launchDesktop(kit);
  try {
    const page = await app.firstWindow();
    page.setDefaultTimeout(15000);
    const decisions = [];
    page.on('request', req => {
      const url = new URL(req.url());
      if (url.searchParams.get('action') === 'desktop') decisions.push(req.postDataJSON().action);
      if (url.searchParams.get('action') === 'resume' ||
          /\/access\/(decision|request-permission|open-settings|catalog)$/.test(url.pathname)) decisions.push(url.pathname);
    });
    await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
    await sessionList(page).getByTestId('session-item-' + sid).locator('button.session-item').click();
    const frame = chat(page);
    const allow = frame.getByRole('button', {name:/^(Always allow control and continue|长期允许查看和操作并继续)$/});
    await allow.waitFor();
    assert.equal(await frame.locator('.turn-desktop-review').count(), 1);
    await frame.getByText('com.demo.Alpha', {exact:true}).first().waitFor();
    const draft = frame.locator('textarea.composer-textarea');
    await draft.fill('Keep this draft during application review');
    const url = page.url();
    await allow.click();
    const read = name => page.evaluate(async path => (await fetch(path)).json(), name+'?session_id='+sid);
    const child = await waitUntil(async () => (await read(path)).successor_id,
      {label:'one application approval creates a continuation'});
    await waitUntil(async () => (await read(path.slice(0,path.lastIndexOf('/')+1)+child)).status === 'completed',
      {label:'completed inline continuation'});
    await frame.getByRole('button',{name:/^(Switch to view only|改为仅查看)$/}).waitFor();
    assert.equal((await read(path)).successor_id, child);
    assert.equal(await draft.inputValue(), 'Keep this draft during application review');
    assert.equal(page.url(), url);
    assert.deepEqual(decisions, ['allow']);
    assert.equal(existsSync(join(kit.stage, 'requested')), false);
  } finally {
    await app.close();
  }
}

// Only the recording helper receives the request. No real OS grants are touched.
export async function reviewPermissions(kit, sid) {
  const app = await launchDesktop(kit);
  try {
    const page = await app.firstWindow();
    page.setDefaultTimeout(15000);
    const requests = [];
    page.on('request', request => {
      const url = new URL(request.url());
      if (url.searchParams.get('action') === 'desktop') requests.push(request.postDataJSON().action);
      if (url.searchParams.get('action') === 'resume' ||
          /\/access\/(request-permission|open-settings)$/.test(url.pathname)) requests.push(url.pathname);
    });
    await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
    await sessionList(page).getByTestId('session-item-' + sid).locator('button.session-item').click();
    const button = name => chat(page).getByRole('button', {name});
    const start = button(/^(Open System Settings and continue when ready|前往系统授权，完成后继续)$/);
    await start.waitFor();
    assert.equal(existsSync(join(kit.stage, 'requested')), false);
    await start.click();
    await button(/^(Cancel automatic continuation|取消自动继续)$/).click();
    await start.waitFor();
    assert.equal(existsSync(join(kit.stage, 'requested')), true);
    // A late OS grant is now eligible for manual continuation only.
    const grant = join(kit.stage, 'authorized');
    writeFileSync(grant, '');
    await page.reload();
    await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
    await sessionList(page).getByTestId('session-item-' + sid).locator('button.session-item').click();
    await button(/^(Continue|继续)$/).waitFor();
    unlinkSync(grant);
    assert.deepEqual(requests, ['request_system','cancel_auto']);
  } finally {
    await app.close();
  }
}
