// Opt-in end-to-end acceptance. Only an isolated, synthetic native window is
// authorized. The model sees only its accessibility tree via the packaged CUA.
import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { setTimeout as sleep } from 'node:timers/promises';
import { terminateChildProcess, waitUntil } from '../lib/env.mjs';
import { chat, guest, sessionList } from '../lib/plugin_frames.mjs';
import { generateTasks, judge } from './background_actions.mjs';
import { desktopEnvironment, startBackgroundDesktop } from './background_desktop.mjs';
import { startModel } from './background_model.mjs';
import { startTransport } from './background_transport.mjs';
import { api } from './live_desktop.mjs';
import { fixture } from './probe.mjs';

const cua = '/api/v1/p/agistack.cua';
const router = '/api/v1/p/agistack.llm-router';
const sessions = '/api/v1/p/agistack.agent-runtime/sessions';
const reads = new Set([
  'getCapabilities',
  'getApp',
  'listWindows',
  'getInputCapabilities',
  'screenshot',
  'getState',
]);

async function nativeWindow(t, root, page) {
  if (process.platform === 'darwin') return fixture(t, 'Background.swift');
  assert.equal(process.platform, 'win32');
  const env = desktopEnvironment(root);
  const file = join(root, 'feedback.json');
  const exe = join(root, 'Background.exe');
  execFileSync(
    join(process.env.SystemRoot, 'Microsoft.NET', 'Framework64', 'v4.0.30319', 'csc.exe'),
    [
      '/nologo',
      '/target:winexe',
      '/optimize+',
      '/warnaserror+',
      '/langversion:5',
      '/out:' + exe,
      '/r:System.Windows.Forms.dll',
      '/r:System.Drawing.dll',
      '/r:System.Web.Extensions.dll',
      resolve('tests/e2e/cua/Background.cs'),
    ],
    { env, stdio: 'inherit', windowsHide: true },
  );
  const child = spawn(exe, [file], { env, stdio: 'ignore' });
  t.after(() => terminateChildProcess(child));
  const state = () => JSON.parse(readFileSync(file, 'utf8'));
  await waitUntil(() => state().pid === child.pid, { label: 'WinForms launch' });
  const prefix = 'windows.' + child.pid + '.';
  const apps = await api(page, cua + '/access/catalog?q=' + encodeURIComponent(prefix));
  const matches = apps.filter((app) => app.id.startsWith(prefix));
  assert.equal(matches.length, 1, 'expected one live WinForms application');
  return { id: matches[0].id, child, state, file };
}

async function submit(page, id, round) {
  const ui = chat(page);
  await ui
    .locator('.composer-textarea')
    .fill(
      round.marker +
        ' Use Computer Use to read the current Task in the authorized ' +
        id +
        ' window CUA Background. Perform it once with virtual input, check the result and reply only with the receipt.',
    );
  await ui.locator('.composer-send-btn').evaluate((button) => button.click());
  return waitUntil(
    async () => {
      const sid = (await api(page, sessions))[0]?.session_id;
      if (!sid) return false;
      const events = await api(page, sessions + '/' + sid + '/events');
      return (
        events.some((e) => e.event_type === 'user_message' && JSON.stringify(e).includes(round.marker)) && sid
      );
    },
    { label: 'new Electron chat turn', intervalMs: 250, timeoutMs: 30000 },
  );
}

async function runTurn(page, sid, transport, round) {
  const path = sessions + '/' + sid;
  const approved = new Set();
  const deadline = Date.now() + 420000;
  while (Date.now() < deadline) {
    transport.check();
    const pending = await api(page, path + '/approvals');
    for (const p of pending) {
      assert.equal(p.session_id, sid);
      assert.equal(p.kind, 'tool_approval');
      assert.equal(p.tool_name, 'cua_run_code');
      assert.ok(round.calls.has(p.call_id), 'unexpected approval request');
      assert.deepEqual(JSON.parse(p.raw_arguments), round.calls.get(p.call_id));
      if (approved.has(p.call_id)) continue;
      await api(page, path + '/approvals/' + encodeURIComponent(p.call_id), { decision: 'approve_once' });
      approved.add(p.call_id);
    }
    const events = await api(page, path + '/events');
    const data = (type) => events.filter((e) => e.event_type === type).map((e) => e.payload.data);
    const failure = data('tool_result').find((r) => r.is_error);
    if (failure)
      throw Error(
        'CUA request failed ' +
          String(failure.error?.code)
            .replace(/[^A-Z0-9_]/g, '')
            .slice(0, 60),
      );
    const end = data('turn_end').at(-1);
    if (end) {
      transport.check();
      assert.equal(end.reason, 'completed');
      assert.ok(round.finished && round.wrote);
      const rows = data('tool_result');
      assert.equal(rows.length, round.calls.size);
      const methods = [],
        dispatch = [];
      for (const row of rows) {
        assert.ok(round.calls.has(row.call_id));
        const record = JSON.parse(row.content[0].text);
        assert.deepEqual(record.held_inputs, []);
        assert.ok(!record.tool_records.some((t) => t.is_error));
        methods.push(...record.tool_records.map((t) => t.arguments.method));
        dispatch.push(...record.output.inspected.filter((value) => value?.dispatched));
      }
      assert.equal(methods.filter((m) => m === 'screenshot').length, 1);
      assert.ok(
        methods.indexOf('getState') >= 0 && methods.indexOf('getState') < methods.indexOf('screenshot'),
      );
      assert.ok(methods.lastIndexOf('getState') > methods.indexOf('screenshot'));
      assert.ok(dispatch.length > 0 && dispatch.every((d) => d.systemPointerMoved === false));
      const reply = data('assistant_message').at(-1).content[0].text;
      assert.match(reply, /^OK-[a-f0-9]{8}$/);
      return { reply, methods, dispatch, approvalCount: approved.size };
    }
    await sleep(300);
  }
  throw Error('Timed out waiting for the Desktop turn');
}

async function runRound(page, probe, transport, task, row) {
  await sessionList(page).getByTestId('ws-new-session').click();
  await sleep(800);
  const round = transport.start();
  row.steps = round.steps;
  writeFileSync(probe.file + '.task', JSON.stringify(task));
  await waitUntil(() => probe.state().round === task.round, { label: 'fresh target state' });
  const before = probe.state();
  assert.equal(before.actions, 0);
  assert.equal(before.interference, false);
  assert.equal(before.pid, probe.child.pid);
  const sid = await submit(page, probe.id, round);
  try {
    const trace = await runTurn(page, sid, transport, round);
    Object.assign(row, trace);
    const status = await api(page, cua + '/status?session_id=' + encodeURIComponent(sid));
    assert.ok(status.system_input_blocked && !status.input.system && !status.input.uncertain);
    await sleep(250);
    const after = probe.state();
    const actual = trace.methods.filter((method) => !reads.has(method));
    judge(before, after, { kind: task.kind, actual, reply: trace.reply, held: status.input.held });
    row.passed = true;
  } finally {
    Object.assign(row, { before, after: probe.state(), capabilities: round.caps });
    await api(page, cua + '/reset', { session_id: sid });
  }
}

test(
  'Desktop CUA with a real local model and native background events',
  {
    skip: process.env.AGISTACK_CUA_BACKGROUND_LIVE !== '1',
    timeout: 3000000,
  },
  async (t) => {
    const root = mkdtempSync(join(realpathSync(tmpdir()), 'cua-bg-'));
    const output = resolve('target', 'cua-background');
    mkdirSync(output, { recursive: true });
    const report = { platform: process.platform, model: 'Qwen2.5-3B-Instruct Q4_K_M', rounds: [] };
    const save = () =>
      writeFileSync(join(output, process.platform + '.json'), JSON.stringify(report, null, 2) + '\n');
    save();
    try {
      const page = await startBackgroundDesktop(t, root);
      const endpoint = await startModel(t, root);
      const probe = await nativeWindow(t, root, page);
      const id = probe.id;
      const transport = await startTransport(t, endpoint, id);
      const grants = await api(page, cua + '/access/decision', { id, decision: 'always_allow' });
      try {
        assert.deepEqual(
          grants.grants.map((g) => g.id),
          [id],
        );
        const configured = await api(page, router + '/configure', transport.config);
        assert.ok(configured.ok && configured.model_id === transport.config.model);
        await page.reload();
        await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
        await chat(page).locator('.composer-textarea').waitFor();
        const selector = guest(page, 'agistack.llm-router', 'composer.model-selector').getByTestId(
          'composer-model-selector',
        );
        await waitUntil(
          async () => (await selector.getAttribute('title'))?.includes(transport.config.model),
          { label: 'local model' },
        );
        for (const task of generateTasks()) {
          const start = Date.now();
          const row = { task, passed: false };
          report.rounds.push(row);
          try {
            await runRound(page, probe, transport, task, row);
          } finally {
            row.durationMs = Date.now() - start;
            save();
            t.diagnostic(
              'Round ' +
                task.round +
                ' ' +
                task.kind +
                ' ' +
                (row.passed ? 'PASS' : 'FAIL') +
                ' ' +
                JSON.stringify(row.after),
            );
          }
        }
        assert.equal(new Set(report.rounds.map((r) => r.reply)).size, 10);
      } finally {
        await api(page, cua + '/access/revoke', { id });
        assert.deepEqual((await api(page, cua + '/access/applications')).grants, []);
        assert.equal((await api(page, cua + '/access/system-input')).blocked, true);
        report.revoked = true;
        save();
      }
    } finally {
      t.after(() => rmSync(root, { recursive: true, force: true, maxRetries: 6 }));
    }
  },
);
