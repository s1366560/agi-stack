// Exercise the signed Cloud shell with real administrator and viewer leases.
// Previewing, dismissing and reviewing must never submit the user's draft.
import assert from 'node:assert/strict';
import { createRequire } from 'node:module';
import { join } from 'node:path';
import test from 'node:test';
import { randomSecret, REPO_ROOT } from './lib/env.mjs';
import { botSurfaces, chat, clickGuestControl, guest } from './lib/plugin_frames.mjs';
import { startCloudWithSuperadmin } from './lib/scenario_helpers.mjs';
import { seedPendingView } from './lib/pending_frame.mjs';
import { signedPackages } from './lib/signed_packages.mjs';

const { chromium } = createRequire(join(REPO_ROOT, 'apps/web/package.json'))('playwright-core');
const web = process.env.AGISTACK_WEB_DIST ?? join(REPO_ROOT, 'apps/web/dist');
const draft = '整理本周的工作进展';
const composer = page => chat(page).locator('.composer-textarea');
const nav = (page, id) => page.getByTestId('nav-view-agistack.' + id).click();

async function capture(page, name) {
  const dir = process.env.AGISTACK_REVIEW_DIR;
  if (dir) await page.screenshot({ path: join(dir, 'journey-' + name + '.png'), scale: 'css' });
}

async function open(browser, url, email, password, prepare) {
  const page = await browser.newPage({ locale: 'zh-CN', viewport: { width: 1280, height: 800 } });
  page.setDefaultTimeout(20000);
  const errors = [];
  page.on('pageerror', error => errors.push(error.name));
  await page.addInitScript(() => {
    if (window !== top) return;
    localStorage.setItem('agistack.locale', 'zh-CN');
    localStorage.setItem('agistack.theme.preference', 'dark');
  });
  await prepare?.(page);
  await page.goto(url);
  await page.getByTestId('host-login-email').fill(email);
  await page.getByTestId('host-login-password').fill(password);
  await page.getByTestId('host-login-submit').click();
  await nav(page, 'agent-runtime:chat');
  await composer(page).waitFor();
  assert.equal(new URL(page.url()).origin, new URL(url).origin);
  assert.match(await page.title(), /AGI Stack/);
  const writes = [];
  page.on('request', req => {
    const path = new URL(req.url()).pathname;
    if (req.method() === 'GET' || !path.startsWith('/api/v1/p/')) return;
    if (path === '/api/v1/p/agistack.cloud-edge/devices/presence' && req.method() === 'POST') return;
    writes.push(req.method() + ' ' + path);
  });
  await composer(page).fill(draft);
  return { page, async finish() {
    assert.equal(await composer(page).inputValue(), draft);
    assert.deepEqual(writes, []);
    assert.deepEqual(errors, []);
    await page.close();
  } };
}

async function searchSidebar(page, t) {
  const labels = await page.locator('.nav-btn:visible').allInnerTexts();
  assert.ok(labels.includes('设备与远程任务'));
  await composer(page).press('Control+k');
  const palette = page.getByTestId('command-palette');
  const input = palette.getByRole('combobox');
  await input.waitFor();
  await capture(page, '03-palette-' + labels.length);
  for (const label of labels) {
    await input.fill(label);
    // "Settings" is both a destination and the group name of all its subpages.
    const title = page.getByText(label, { exact: true }).and(page.locator('.pill + span'));
    const match = palette.getByRole('option').filter({ has: title });
    await match.first().waitFor();
    assert.equal(await match.count(), 1, label);
    if (label === '设备与远程任务') await capture(page, '04-search-' + labels.length);
  }
  await input.press('Escape');
  await palette.waitFor({ state: 'hidden' });
  assert.equal(await composer(page).inputValue(), draft);
  t.diagnostic(labels.length + ' sidebar labels resolved to exactly one matching option');
}

async function checkModelPlacement(page) {
  await guest(page, 'agistack.llm-router', 'composer.model-selector').getByTestId('composer-model-selector').waitFor();
  const send = await chat(page).locator('.composer-send-btn').boundingBox();
  // ResizeObserver used to echo the preceding frame's dimensions indefinitely.
  // A single screenshot could catch the one good frame between two overlaps.
  const right = await page.locator('[data-chat-slot="model"] > span').evaluate(async el => {
    let edge = 0;
    for (let i = 0; i < 10; i++) {
      await new Promise(resolve => requestAnimationFrame(resolve));
      edge = Math.max(edge, el.getBoundingClientRect().right);
    }
    return edge;
  });
  assert.ok(right <= send.x, 'model selector must never overlap Send');
}

async function previewAcrossLayouts(page) {
  const preview = chat(page).getByTestId('echo-preview');
  for (const width of [1440, 1280, 1100, 390]) {
    await page.setViewportSize({ width, height: 860 });
    const diagnostics = chat(page).locator('.model-notice details');
    if (await diagnostics.getAttribute('open') === null) {
      await clickGuestControl(diagnostics.getByText('连接测试', {exact:true}));
    }
    await clickGuestControl(diagnostics.getByRole('button', { name: '试用回显' }));
    await preview.waitFor();
    assert.equal(await preview.innerText(), draft);
    const box = await preview.boundingBox();
    assert.ok(box.x >= 0 && box.x + box.width <= width + 1, 'preview must fit ' + width);
    if (width === 390) await checkModelPlacement(page);
    await capture(page, '02-preview-' + width);
    await chat(page).locator('.echo-test button').click();
    await preview.waitFor({ state: 'hidden' });
    assert.equal(await composer(page).inputValue(), draft);
  }
  await page.setViewportSize({ width: 1280, height: 800 });
  // Widening must recover the label after the compact layout.
  await page.waitForFunction(() => document.querySelector('[data-chat-slot="model"]')?.offsetWidth >= 150);
}

async function reviewRecords(page) {
  await nav(page, 'orchestration:schedules');
  const schedules = guest(page, 'agistack.orchestration');
  await schedules.getByText('定时计划仅可查看').waitFor();
  await schedules.getByText('暂无已注册的定时计划。').waitFor();
  assert.equal(await schedules.locator('.schedule-editor').count(), 0);
  await capture(page, '06-schedules');
  const tabs = page.getByRole('tablist', { name: '定时任务与工作流' });
  const tab = name => tabs.getByRole('tab', { name, exact: true });
  await tab('后台任务').click();
  await page.waitForURL(url => url.hash === '#/automations/schedules/jobs');
  await tab('会话目标').click();
  await page.waitForURL(url => url.hash === '#/automations/schedules/goals');
  await page.goBack();
  await tabs.getByRole('tab', { name: '后台任务', selected: true }).waitFor();
  await page.goForward();
  await tabs.getByRole('tab', { name: '会话目标', selected: true }).waitFor();
  await schedules.getByText('当前会话尚未设置目标。').waitFor();
  assert.equal(await page.locator('iframe[data-slot="orchestration.workflows"]:visible').count(), 0);
  await capture(page, '07-goal');

  await tab('工作流').click();
  await page.waitForURL(url => url.hash === '#/automations/workflows');
  await guest(page, 'agistack.workflows', 'orchestration.workflows').getByText('当前工作区暂无可用的工作流。').waitFor();
  await nav(page, 'mcp:mcp');
  const mcp = guest(page, 'agistack.mcp');
  await mcp.getByText('服务器列表只读').waitFor();
  assert.equal(await mcp.getByRole('textbox').count(), 0);
  await capture(page, '08-mcp');
  await nav(page, 'subagent-team:team');
  await guest(page, 'agistack.subagent-team').getByText('暂无团队任务。').waitFor();
  await capture(page, '09-team');
  await nav(page, 'memory-graph:memory');
  const memory = guest(page, 'agistack.memory-graph');
  await memory.getByText('暂无已保存的记忆。').waitFor();
  assert.equal(await memory.getByRole('button', { name: /保存记忆|提炼当前会话/ }).count(), 0);
  await capture(page, '10-memory');
  await nav(page, 'observability:observability');
  const audit = guest(page, 'agistack.observability');
  await audit.getByText(/当前筛选条件下暂无已记录的审计决策/).waitFor();
  assert.equal(await audit.getByRole('button', { name: /提炼当前会话/ }).count(), 0);
  await capture(page, '11-audit');
  await nav(page, 'cloud-edge:cloud-edge-devices');
  const devices = guest(page, 'agistack.cloud-edge');
  await devices.getByText('此账号尚未注册设备。').waitFor();
  assert.equal(await devices.getByRole('button', { name: /派发/ }).count(), 0);
  await capture(page, '12-devices');
  await nav(page, 'deliverables:changes');
  const files = guest(page, 'agistack.deliverables');
  await files.getByText('当前环境不支持查看本地文件变更。').waitFor();
  await files.getByText('本次会话的报告和文件会出现在这里。').waitFor();
  await capture(page, '13-deliverables');
  await nav(page, 'agent-runtime:chat');
}

test('Cloud preview, full sidebar searches and read-only reviews preserve the draft without submitting', {
  timeout: 600000,
}, async t => {
  const kit = signedPackages();
  t.after(kit.cleanup);
  const env = { ...kit.options.env };
  for (const key of Object.keys(process.env)) if (key.endsWith('_API_KEY')) env[key] = null;
  const { host, adminLogin, adminAuth, adminEmail, adminPassword, cleanup } = await startCloudWithSuperadmin(t, {
    adminPassword: randomSecret() + '!Aa', hostOpts: { env, extraArgs: ['--web-dist', web] },
  });
  await kit.install(host, [
    'llm-router', 'agent-runtime', 'tools-workspace', 'cloud-sandbox', 'cloud-edge', 'rightbar', 'skills-rules',
  ], adminAuth);
  const email = 'reader@example.test', password = randomSecret() + '!Aa';
  await host.createUser({ email, password, display_name: 'Reader', role: 'viewer', tenant_id: adminLogin.tenant_id }, adminAuth);
  const browser = await chromium.launch({ headless: true, ...(process.env.CHROME_BIN
    ? { executablePath: process.env.CHROME_BIN } : { channel: 'chrome' }) });
  cleanup.add(() => browser.close());
  const admin = await open(browser, host.url, adminEmail, adminPassword);
  const configure = chat(admin.page).getByRole('button', { name: '配置模型' });
  await configure.waitFor();
  await capture(admin.page, '01-draft');
  for (const id of ['toggle-rightbar-btn', 'toggle-bottom-btn']) {
    assert.equal(await chat(admin.page).getByTestId(id).count(), 0);
  }
  await searchSidebar(admin.page, t);
  await clickGuestControl(configure);
  const models = guest(admin.page.getByTestId('settings-modal'), 'agistack.llm-router');
  await models.getByTestId('llm-models-settings-panel').waitFor();
  await models.getByTestId('llm-provider-select').waitFor();
  await capture(admin.page, '05-configure');
  await admin.page.getByTestId('settings-close-btn').click();
  await admin.page.getByTestId('settings-modal').waitFor({ state: 'hidden' });
  await previewAcrossLayouts(admin.page);
  await admin.finish();

  await kit.install(host, [
    'orchestration', 'workflows', 'plan-todo', 'deliverables', 'subagent-team', 'memory-graph', 'mcp',
    'observability', 'bot-agent-bridge', 'bot',
  ], adminAuth);
  const reader = await open(browser, host.url, email, password);
  const { page } = reader;
  await chat(page).getByRole('button', { name: '复制配置说明' }).waitFor();
  assert.equal(await chat(page).getByRole('button', { name: '配置模型' }).count(), 0);
  assert.equal(await page.locator('iframe[data-plugin-frame="agistack.bot"][data-slot="header.actions"]').count(), 0);
  await capture(page, '05-reader');
  await searchSidebar(page, t);
  await reviewRecords(page);
  await reader.finish();

  // Keep the outage active through background reconnects until a real click retries it.
  const source = await seedPendingView(kit, host, adminAuth, {empty:true});
  const pending = url => url.pathname === source;
  const owner = await open(browser, host.url, adminEmail, adminPassword, async page => {
    await page.route(pending, async route => {
      if (await page.evaluate(() => window.retryClicked === true)) return route.continue();
      return route.fulfill({ status: 422, json: { error: 'injected outage' } });
    });
  });
  const bot = botSurfaces(owner.page);
  await clickGuestControl(bot.header);
  await bot.app.waitFor();
  await capture(owner.page, '14-bot');
  const dialog = owner.page.locator('dialog.standalone-view');
  await dialog.getByRole('button', { name: '关闭', exact: true }).click();
  await dialog.waitFor({ state: 'hidden' });
  const bell = owner.page.locator('[data-chat-slot="header"] .host-bell:visible');
  await bell.click();
  const notices = owner.page.locator('.host-notifications');
  const retry = notices.getByRole('button', { name: '重新检查' });
  await retry.evaluate(node => node.addEventListener('click', () => { window.retryClicked = true; }, { once: true, capture: true }));
  await capture(owner.page, '15-retry');
  const [receipt] = await Promise.all([
    owner.page.waitForResponse(r => r.ok() && pending(new URL(r.url()))),
    retry.click(),
  ]);
  assert.equal(receipt.request().method(), 'GET');
  await notices.getByText('当前没有异常').waitFor();
  await capture(owner.page, '15-checked');
  await owner.page.keyboard.press('Escape');
  await notices.waitFor({ state: 'hidden' });
  assert.ok(await bell.evaluate(node => document.activeElement === node));
  await owner.finish();
});
