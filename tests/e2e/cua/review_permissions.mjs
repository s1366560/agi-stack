import assert from 'node:assert/strict';
import { writeFileSync, unlinkSync } from 'node:fs';
import { join } from 'node:path';
import { chat, guest, sessionList } from '../lib/plugin_frames.mjs';
import { launchDesktop } from './electron.mjs';

// Reopen a paused operation in the actual Desktop shell. Navigating to
// permissions must neither request a grant nor resume the interrupted task.
export async function reviewPermissions(kit, sid) {
  const app = await launchDesktop(kit);
  try {
    const page = await app.firstWindow();
    page.setDefaultTimeout(15000);
    const requests = [];
    page.on('request', (request) => {
      const url = new URL(request.url());
      if (url.searchParams.get('action') === 'resume' ||
          /\/access\/(request-permission|open-settings)$/.test(url.pathname)) {
        requests.push(url.pathname);
      }
    });
    await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
    await sessionList(page).getByTestId('session-item-' + sid).locator('button.session-item').click();
    await chat(page).getByRole('button', { name: /^(Review permissions|查看权限)$/ }).click();
    await guest(page, 'agistack.cua').getByTestId('cua-settings-panel').getByRole('searchbox').waitFor();
    // Change only the recording helper's simulated permission. On returning
    // to the chat, the UI should offer continuation without a manual refresh.
    const grant = join(kit.stage, 'authorized');
    writeFileSync(grant, '');
    await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
    await chat(page).getByRole('button', { name: /^(Continue|继续)$/ }).waitFor();
    unlinkSync(grant);
    assert.deepEqual(requests, []);
  } finally {
    await app.close();
  }
}
