import assert from 'node:assert/strict';
import test from 'node:test';
import { buildCall, generateTasks, judge, methodsFor, modelRequest } from './background_actions.mjs';

test('one real native job per input family and randomized positions inside the canvas', () => {
  const tasks = generateTasks();
  assert.equal(tasks.length, 10);
  assert.equal(new Set(tasks.map((t) => t.kind)).size, 10);
  for (const [i, t] of tasks.entries()) {
    assert.equal(t.round, i + 1);
    assert.ok(t.x >= 150 && t.x <= 420 && t.y >= 490 && t.y <= 680);
    assert.ok(t.toX >= 580 && t.toX <= 820 && t.toY >= 490 && t.toY <= 680);
    assert.match(t.key, /^F[5-8]$/);
    assert.match(t.code, /^窗-[0-9]{4}$/);
    assert.ok(t.prompt.length < 235);
    assert.ok(!t.prompt.includes('OK-'));
  }
});

test('allow only bounded operations, literal arguments and the exact fixture', () => {
  const app = 'org.agistack.CuaProbe.33';
  const run = (value) => buildCall(app, value);
  for (const bad of [
    { action: 'activate' },
    { action: 'text', code: '"); return 1; //' },
    { action: 'key', key: 'Meta' },
    { action: 'left', x: 42, y: -1 },
    { action: 'drag', x: 300, y: 550, toX: 9999, toY: 500 },
    { action: 'right', x: 345, y: 666, useSystemInput: true },
  ])
    assert.throws(() => run(bad));
  const call = run({ action: 'toggle', x: 240, y: 505 });
  assert.ok(call.code.includes(JSON.stringify(app)));
  assert.match(call.code, /mouseMove.*toggleMouse.*down.*finally.*toggleMouse.*up/s);
  assert.doesNotMatch(call.code, /useSystemInput|activate|listApps|clipboard/);
  for (const kind of generateTasks().map((t) => t.kind)) {
    assert.ok(methodsFor(kind).length > 0);
  }
});

test('model receives UI evidence only, never the native scoring channel', () => {
  const request = modelRequest('Task: roll down here', 'act');
  assert.equal(request.model, 'cua-local');
  assert.ok(request.messages.some((m) => m.content.includes('Task: roll down here')));
  assert.doesNotMatch(JSON.stringify(request), /\.task|feedback\.json/);
  assert.throws(() => modelRequest('', 'act'));
});

test('a receipt alone cannot pass a round or hide interference', () => {
  const data = { pid: 101, round: 1, foreground: 40, pointerX: 100, pointerY: 50, interference: false };
  const after = { ...data, success: true, receipt: 'OK-10be77ad', actions: 1 };
  const result = { kind: 'key', actual: ['sendKeyEvent', 'sendKeyEvent'], reply: after.receipt, held: 0 };
  assert.doesNotThrow(() => judge(data, after, result));
  for (const changes of [
    { success: false },
    { interference: true },
    { actions: 2 },
    { foreground: 41 },
    { pointerX: 0 },
    { round: 2 },
    { pid: 111 },
  ]) {
    assert.throws(() => judge(data, { ...after, ...changes }, result));
  }
  for (const changes of [{ reply: 'OK-other' }, { held: 1 }, { actual: ['pressKey'] }]) {
    assert.throws(() => judge(data, after, { ...result, ...changes }));
  }
});

test('model can only report after a new receipt is visible', () => {
  const request = (tree) => modelRequest(tree, 'verify').grammar;
  assert.doesNotMatch(request('No read-back yet'), /report/);
  assert.match(request('Result: OK-1bb23cd4'), /report/);
  assert.doesNotMatch(request('Result: OK-1bb23cd4'), /observe|1bb23cd4/);
  assert.match(request('No read-back yet'), /observe/);
});

test('a new decision needs a complete, safe tool result', async () => {
  const { observation } = await import('./background_transport.mjs');
  const result = { caps: { screenshot: true, coordinateSpace: 'screenshot' }, tree: 'Task: Example' };
  const read = (patch) =>
    observation({
      role: 'tool',
      content: JSON.stringify({
        output: { result },
        held_inputs: [],
        output_truncated: false,
        ...patch,
      }),
    });
  assert.deepEqual(read({}), result);
  assert.throws(() => read({ output_truncated: true }));
  assert.throws(() => read({ held_inputs: ['shift'] }));
  assert.throws(() => read({ output: { result: { tree: 'Task: Example' } } }));
});

test('every generated program inspects one receipt per operation, including releases', async () => {
  const { runInNewContext } = await import('node:vm');
  for (const task of generateTasks()) {
    const { kind: action, x, y, toX, toY, key, code } = task;
    const args =
      action === 'text'
        ? { code }
        : ['key', 'shortcut'].includes(action)
          ? { key }
          : action === 'drag'
            ? { x, y, toX, toY }
            : { x, y };
    const call = buildCall('windows.100.200', { action, ...args });
    const timeline = [],
      receipts = [];
    const win = {
      title: 'CUA Background',
      async getInputCapabilities() {
        timeline.push('capabilities');
        return { screenshot: true, coordinateSpace: 'screenshot' };
      },
      async getSnapshot() {
        timeline.push('readback');
        return { elements: [{ title: 'OK-12345678' }] };
      },
      async getScreenshot() {
        timeline.push('screenshot');
      },
    };
    for (const method of methodsFor(action)) {
      win[method] = async () => {
        timeline.push(method);
        return method;
      };
    }
    const cua = { getApp: async () => ({ getWindows: async () => [win] }) };
    const output = await runInNewContext(
      '(async()=>{' + call.code + '})()',
      { cua, inspect: (value) => receipts.push(value) },
      { timeout: 500 },
    );
    assert.ok(output.issued);
    assert.equal(output.tree, 'OK-12345678');
    assert.deepEqual(timeline, ['capabilities', 'screenshot', ...methodsFor(action), 'readback']);
    assert.deepEqual(receipts, methodsFor(action));
  }
});

test('observation passes native control text without opaque element IDs', async () => {
  const { runInNewContext } = await import('node:vm');
  const win = {
    title: 'CUA Background',
    async getInputCapabilities() {
      return { screenshot: true, coordinateSpace: 'screenshot' };
    },
    async getSnapshot() {
      return {
        elements: [
          { title: 'Task: First', elementId: 'do-not-prompt-with-element-IDs' },
          { title: 'Task: First', value: 'Second' },
          { description: 'Result', value: 'OK-deadbeef' },
        ],
      };
    },
  };
  const cua = { getApp: async () => ({ getWindows: async () => [win] }) };
  const { code } = buildCall('windows.100.200', { action: 'observe' });
  const observation = await runInNewContext('(async()=>{' + code + '})()', { cua }, { timeout: 500 });
  assert.equal(observation.tree, 'Task: First\nSecond\nResult\nOK-deadbeef');
});

test('tool diagnostics expose the native code without returning raw messages', async () => {
  const { observation } = await import('./background_transport.mjs');
  assert.throws(
    () =>
      observation({
        role: 'tool',
        content: 'PTC_EXCEPTION: NATIVE_HELPER_ERROR: cua_request_failed(invalid_window): sensitive',
      }),
    (err) => err.message.includes('invalid_window') && !err.message.includes('sensitive'),
  );
});
