// Signed plugin in a private Electron profile. Optional macOS helper preflight
// only reads status. The UI never requests OS permissions or acts on real apps.
import assert from 'node:assert/strict';
import { launchDesktop } from './electron.mjs';
import { join, resolve } from 'node:path';
import test from 'node:test';

import { guest } from '../lib/plugin_frames.mjs';
import { startHost } from '../lib/host_process.mjs';
import { signedPackages } from '../lib/signed_packages.mjs';
import { writeFileSync } from 'node:fs';
import { release } from '../lib/stream_upgrade.mjs';
import { installLocalPluginAndWait } from '../lib/scenario_helpers.mjs';

const api = '/api/v1/p/agistack.cua/access/';
const allowId = 'com.example.CuaUiProbe';
const denyId = 'com.example.CuaUiOther';
const screenshots = process.env.AGISTACK_CUA_UI_SCREENSHOTS;
const helper = process.platform === 'darwin' && process.env.AGISTACK_CUA_TEST_HELPER;

async function launch(kit, run) {
  const app = await launchDesktop(kit);
  try {
    const page = await app.firstWindow();
    page.setDefaultTimeout(15000);
    // Attach before the first CUA navigation, after the Electron shell has booted.
    await page.getByTestId('nav-view-agistack.cua:computer-use').waitFor();
    const errors = [];
    page.on('pageerror', (error) => errors.push(error.name));
    page.on('console', (msg) => {
      if (['warning', 'error'].includes(msg.type())) errors.push(msg.type());
    });
    page.on('request', (req) => {
      const path = new URL(req.url()).pathname;
      if (path === api + 'request-permission' || path === api + 'open-settings' || path === api + 'catalog') errors.push(path);
    });
    try {
      const cua = guest(page, 'agistack.cua');
      const open = async () => {
        await page.getByTestId('nav-view-agistack.cua:computer-use').click();
        if (!helper || kit.options.env.AGISTACK_CUA_HELPER_BIN !== resolve(helper)) {
          await cua.getByTestId('cua-helper-warning').waitFor();
        }
        await cua.getByTestId('cua-settings-panel').getByRole('searchbox').waitFor();
      };
      await open();
      assert.equal(new URL(page.url()).hostname, '127.0.0.1');
      assert.match(await page.title(), /AGI Stack/i);
      assert.equal(await page.locator('vite-error-overlay').count(), 0);
      const panel = cua.getByTestId('cua-settings-panel');
      const check = async (name) => {
        assert.ok(await panel.evaluate((el) => el.clientWidth > 0 && el.scrollWidth <= el.clientWidth));
        if (screenshots) await page.screenshot({ path: join(screenshots, name + '.png') });
      };
      const toggle = cua.getByTestId('cua-system-input-toggle');
      assert.equal(await toggle.isChecked(), false);
      assert.ok(await toggle.isDisabled());
      await run({ page, cua, panel, open, check });
      assert.deepEqual(errors, []);
    } catch (error) {
      if (screenshots) await page.screenshot({ path: join(screenshots, 'error.png') });
      console.error({ errors });
      throw error;
    }
  } finally {
    await app.close();
  }
}

async function submit(page, button, action, body) {
  const response = page.waitForResponse((res) => new URL(res.url()).pathname === api + action);
  await button.click();
  const res = await response;
  assert.equal(res.status(), 200, action);
  const {revision, ...decision} = res.request().postDataJSON();
  assert.ok(typeof revision === 'string' && revision.length > 0);
  assert.deepEqual(decision, body);
  return res.json();
}

test(
  'Electron persists and removes Computer Use grants and refusals without OS permission prompts',
  { timeout: 300000 },
  async (t) => {
    const kit = signedPackages();
    t.after(kit.cleanup);
    kit.options.env.AGISTACK_CUA_HELPER_BIN = join(kit.stage, 'missing-helper');
    writeFileSync(kit.options.env.AGISTACK_CUA_HELPER_BIN, 'unavailable');
    const [first, second] = helper
      ? release(kit, 'cua', [], false, {desktopHelper: n => n === 1 ? kit.options.env.AGISTACK_CUA_HELPER_BIN : resolve(helper)})
      : [kit.pack('cua')];
    const install = async spec => {
      kit.trust(kit.options.dataDir, 'desktop');
      const host = await startHost(kit.options);
      try {
        const task = await installLocalPluginAndWait(host, spec, {acceptRisk:false});
        assert.equal(task.status, 'done', task.error);
      } finally {
        await host.stop({keepDirs:true});
      }
    };
    await install(first);

    await launch(kit, async ({ page, cua, panel, check }) => {
      await cua.getByTestId('cua-saved-empty').waitFor();
      if (process.platform === 'darwin') {
        for (const permission of ['accessibility', 'screen_recording']) {
          assert.ok(await cua.getByTestId('cua-request-' + permission).isDisabled());
          assert.ok(await cua.getByTestId('cua-open-settings-' + permission).isDisabled());
        }
        for (const label of ['Accessibility', 'Screen Recording']) {
          for (const action of ['Open settings', 'Request permission']) {
            const button = panel.getByRole('button', { name: new RegExp(action + '.*' + label, 'i') });
            assert.ok(await button.isDisabled());
          }
        }
      }
      await check('empty');
      await panel.getByRole('button', { name: /^(Enter ID manually|手动输入 ID)$/ }).click();
      const input = cua.getByPlaceholder('com.example.Editor');
      for (const [id, decision, name, list] of [
        [allowId, 'always_allow', /^(View and control|查看和操作)$/, 'grants'],
        [denyId, 'always_deny', /^(Always deny|始终拒绝)$/, 'refusals'],
      ]) {
        const button = panel.getByRole('button', { name });
        assert.ok(await button.isDisabled());
        await input.fill(' ' + id + ' ');
        await button.click();
        const confirm = panel.getByRole('group', { name: /^(Confirm decision|确认决定)$/ });
        const summary = await confirm.innerText();
        assert.ok(summary.includes(id));
        assert.match(summary, /all sessions on this desktop|本机所有会话/);
        const data = await submit(page, confirm.getByRole('button', { name: /^(Confirm decision|确认决定)$/ }),
          'decision', { id, decision });
        assert.equal(data[list][0].id, id);
        await cua
          .getByTestId('cua-app-row-' + id)
          .getByText(name)
          .waitFor();
      }
      await check('saved');
    });

    if (helper) {
      await install(second);
      kit.options.env.AGISTACK_CUA_HELPER_BIN = resolve(helper);
    }
    await launch(kit, async ({ page, cua, check, open }) => {
      await cua.getByTestId('cua-app-row-' + allowId).waitFor();
      await cua.getByTestId('cua-app-row-' + denyId).waitFor();
      if (helper) {
        const refreshed = page.waitForResponse((res) => new URL(res.url()).pathname === api + 'system');
        await cua.getByTestId('cua-refresh-btn').click();
        const system = await (await refreshed).json();
        assert.equal(system.helper_available, true);
        assert.equal(system.supports_system_input, false);
        for (const permission of ['accessibility', 'screen_recording']) {
          const row = cua.getByTestId('cua-perm-' + permission);
          await row.locator('.status-' + system[permission]).waitFor();
          assert.ok(await cua.getByTestId('cua-open-settings-' + permission).isEnabled());
          assert.equal(
            await cua.getByTestId('cua-request-' + permission).count(),
            system[permission] === 'granted' ? 0 : 1,
          );
        }
        t.diagnostic(
          'Preflight Accessibility ' + system.accessibility + ', Screen Recording ' + system.screen_recording,
        );
      }
      await page.getByTestId('nav-host:settings').click();
      await page.getByTestId('settings-locale-select').selectOption('zh-CN');
      await page.keyboard.press('Escape');
      await cua
        .getByTestId('cua-app-row-' + allowId)
        .getByText('查看和操作')
        .waitFor();
      await cua
        .getByTestId('cua-app-row-' + denyId)
        .getByText('始终拒绝')
        .waitFor();
      if (process.platform === 'darwin') {
        await cua.getByRole('button', { name: /打开系统设置.*辅助功能/ }).waitFor();
        await cua.getByRole('button', { name: /打开系统设置.*屏幕录制/ }).waitFor();
      }
      await check('localized');
      await page.setViewportSize({ width: 960, height: 620 });
      await check('restart');
      for (const [id, path, key] of [
        [allowId, 'revoke', 'revoked'],
        [denyId, 'retry-approval', 'cleared'],
      ]) {
        const result = await submit(page, cua.getByTestId('cua-ask-again-' + id), path, { id });
        assert.equal(result[key], true);
        await cua.getByTestId('cua-app-row-' + id).waitFor({ state: 'detached' });
      }
      await page.reload();
      await open();
      await cua.getByTestId('cua-saved-empty').waitFor();
      await check('cleared');
    });
  },
);
