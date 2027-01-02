import assert from 'node:assert/strict';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import {REPO_ROOT,waitUntil} from './env.mjs';
import {transport} from './desktop_dual_electron.mjs';

const { _electron } = createRequire(join(REPO_ROOT, 'apps/desktop/package.json'))('playwright-core');

export async function launch(kit, seeds) {
  const { PATH, TMPDIR, LANG, DISPLAY, XAUTHORITY } = process.env;
  const { workspaceDir, dataDir } = kit.options;
  const app = await _electron.launch({
    executablePath: process.env.AGISTACK_PACKAGED_DESKTOP,
    args: ['--user-data-dir=' + join(kit.stage, 'user-data')],
    cwd: workspaceDir, timeout: 90000,
    env: {
      PATH, TMPDIR, LANG, DISPLAY, XAUTHORITY, HOME: kit.stage, ZDOTDIR: kit.stage,
      AGISTACK_WORKSPACE: workspaceDir, AGISTACK_DATA_DIR: dataDir,
      AGISTACK_SEED_PLUGINS_DIR: seeds, AGISTACK_MODELS_DEV_OFFLINE: '1',
    },
  });
  try {
    assert.equal(await app.evaluate(({ app }) => app.isPackaged), true);
    const page = await app.firstWindow({ timeout: 90000 });
    await page.waitForURL(/^http:\/\/127\.0\.0\.1:\d+\//, { timeout: 90000 });
    const host = { ...transport(page, app), dataDir };
    await waitUntil(async () => {
      const state = await host.json('GET', '/api/v1/plugins/bootstrap');
      if (state.status === 'failed') throw Error('Desktop seed installation failed');
      return state.completed;
    }, { label: 'signed Desktop defaults', timeoutMs: 120000 });
    return { app, host, page };
  } catch (error) {
    await app.close();
    throw error;
  }
}
