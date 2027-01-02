// Run the packaged Electron shell with a new home, profile and empty workspace.
// Only the model response is scripted. The publisher, host, MCP processes,
// isolated browser and language server are real. Do not inject any bridge or
// server settings, or point Electron at checkout binaries or a dev Web server.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, realpathSync, readdirSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { basename, join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { profileDefaults } from '../../scripts/lib/profile-defaults.mjs';
import { desktopHostPid, transport } from './lib/desktop_dual_electron.mjs';
import { REPO_ROOT, waitUntil } from './lib/env.mjs';
import { startMockLlm } from './lib/mock_llm.mjs';
import { extractToolResultText, findToolResults, findEventsByType, getEventData } from './lib/scenario_helpers.mjs';
import { packTimeout, signedPackages } from './lib/signed_packages.mjs';

const { _electron } = createRequire(join(REPO_ROOT, 'apps/desktop/package.json'))('playwright-core');
const prefix = '/api/v1/p/agistack.';
const browser = 'mcp__agistack_browser__browser_list_tabs';
const lsp = 'mcp__agistack_lsp__lsp';

async function launch(kit, seeds) {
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

async function verifyConnections(host) {
  for (const id of ['browser', 'lsp']) {
    const status = await host.json('GET', prefix + id + '/status');
    const [server] = status.servers;
    assert.equal(server.name, 'agistack_' + id);
    assert.match(server.program_sha256, /^[a-f0-9]{64}$/);
    assert.equal(server.connected, true, JSON.stringify(server));
    assert.ok(server.tool_count > 0);
    if (id === 'lsp') assert.equal(server.program_status.state, 'selected');
    console.log(id, 'connected, tools:', server.tool_count);
  }
}

async function recoverPeer({ host, page, app }) {
  // Only interrupt the disposable child of this packaged app's own host.
  const ps = (...args) => execFileSync('ps', args, { encoding: 'utf8' });
  const pid = desktopHostPid(ps('-axo', 'pid=,ppid=,comm='), app.process().pid);
  const peer = ps('-axo', 'pid=,ppid=,args=').trim().split('\n')
    .map(row => row.trim().split(/\s+/))
    .filter(([, parent, ...args]) => Number(parent) === pid && /\/agistack-lsp-mcp$/.test(args.join(' ')));
  assert.equal(peer.length, 1, 'one auto-discovered language peer');
  process.kill(Number(peer[0][0]), 'SIGTERM');
  await waitUntil(async () => {
    const {connected, servers} = await host.json('GET', prefix + 'lsp/status');
    const peer = servers[0];
    return !connected && !peer.connected && peer.retryable && peer.error !== 'reconnecting';
  }, { label: 'stopped LSP process is available for manual reconnect' });
  await page.getByTestId('nav-host:plugins').click();
  await page.getByRole('tab', { name: /Installed|已安装/ }).click();
  const status = id => page.getByTestId('installed-plugin-agistack.' + id)
    .getByTestId('sidecar-status-agistack.' + id);
  const ready = id => status(id).and(page.locator('[data-state=ready]')).waitFor();
  await ready('browser');
  const retry = status('lsp').getByRole('button', { name: /Reconnect|重新连接/ });
  // Finish rendering and scrolling the Installed list before timing the POST.
  await retry.click({trial:true});
  const [response] = await Promise.all([
    page.waitForResponse(r => r.request().method() === 'POST' &&
      new URL(r.url()).pathname === prefix + 'lsp/reconnect'),
    retry.click(),
  ]);
  assert.equal(response.status(), 200);
  await ready('lsp');
  host.alive();
}

async function runTools(host, mock, workspace) {
  const post = (path, json) => host.json('POST', path, { json });
  await post(prefix + 'llm-router/configure', {
    provider_id: 'openai_compatible', base_url: mock.openaiBaseUrl,
    model: 'mock-gpt-4', api_key: 'mock', activate: true,
  });
  const { session_id } = await host.createSession({ title: 'First-run MCP' });
  const path = prefix + 'agent-runtime/sessions/' + session_id;
  const file = 'sample.py';
  writeFileSync(join(workspace, file), 'def bridge_check_value():\n    return 42\n\nanswer = bridge_check_value()\n');
  const toolCalls = [
    { id: 'tabs', name: browser, arguments: { backend: 'chrome' } },
    { id: 'definition', name: lsp, arguments: {
      operation: 'goToDefinition', file_path: file, line: 4, character: 13,
    } },
  ];
  mock.enqueueTurns([{ toolCalls }, { text: 'done' }]);
  await post(path + '/messages', { message: 'List isolated tabs and find the Python definition.' });
  const events = await host.json('GET', path + '/events');
  const calls = findEventsByType(events, 'tool_call').map(getEventData);
  const result = name => {
    const matches = calls.filter(c => c.name === name);
    assert.equal(matches.length, 1, name);
    const results = findToolResults(events, matches[0].call_id);
    assert.equal(results.length, 1);
    assert.equal(results[0].is_error, false, extractToolResultText(results[0]));
    return JSON.parse(extractToolResultText(results[0]).split('<system-reminder>')[0].trim());
  };
  const { tabs } = result(browser);
  assert.equal(tabs.length, 1);
  assert.ok(tabs[0].active && tabs[0].backend === 'chrome' && tabs[0].url === 'about:blank');
  const [definition] = result(lsp);
  assert.equal(fileURLToPath(definition.uri), realpathSync(join(workspace, file)));
  assert.deepEqual(definition.range.start, { line: 0, character: 4 });
  assert.equal(findEventsByType(events, 'turn_end').map(getEventData).at(-1)?.reason, 'completed');
  console.log('Verified one isolated Chrome tab and the Python definition at line 1, column 5');
}

test('packaged Desktop discovers and runs signed Browser and LSP without plugin configuration',
  { timeout: 600000 }, async t => {
    assert.ok(process.env.AGISTACK_PACKAGED_DESKTOP, 'Set AGISTACK_PACKAGED_DESKTOP to the packaged executable');
    const publisher = process.env.AGISTACK_E2E_PUBLISHER_BIN;
    const kit = signedPackages(publisher ? {
      cli: (...args) => execFileSync(publisher, args, {stdio:'pipe',timeout:packTimeout(args[0])}),
    } : {});
    const mock = await startMockLlm();
    let running;
    t.after(async () => {
      await running?.app.close();
      await mock.close();
      kit.cleanup();
    });
    const seeds = join(kit.stage, 'seeds');
    mkdirSync(seeds);
    kit.trust(kit.options.dataDir, 'desktop');
    const defaults = profileDefaults(REPO_ROOT, 'desktop').map(id => id.slice('agistack.'.length));
    const packages = await kit.packAll(defaults);
    for (const pkg of packages) copyFileSync(pkg, join(seeds, basename(pkg)));
    running = await launch(kit, seeds);
    const { host } = running;
    const { workspaceDir } = kit.options;
    assert.deepEqual(readdirSync(workspaceDir), []);
    await kit.install(host, ['mcp', 'browser', 'lsp']);
    await verifyConnections(host);
    assert.deepEqual(readdirSync(workspaceDir), []);
    await runTools(host, mock, workspaceDir);
    host.alive();
    await running.app.close();
    running = undefined;
    running = await launch(kit, seeds);
    await verifyConnections(running.host);
    await recoverPeer(running);
    await verifyConnections(running.host);
  });
