// Native policy tests run without Accessibility, Screen Recording or real user windows.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { randomUUID } from 'node:crypto';
import test from 'node:test';

test('macOS CUA guards controller state, stale content and a single background launch', {
  skip: process.platform !== 'darwin',
  timeout: 90000,
}, (t) => {
  const stage = mkdtempSync(join(tmpdir(), 'agi-cua-cold-'));
  t.after(() => rmSync(stage, { recursive: true, force: true }));
  const id = 'org.agistack.CuaLaunch.' + randomUUID();
  const dir = join(stage, 'Cold.app', 'Contents');
  mkdirSync(join(dir, 'MacOS'), { recursive: true });
  writeFileSync(
    join(dir, 'Info.plist'),
    `<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0"><dict><key>CFBundleIdentifier</key><string>${id}</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleExecutable</key><string>Cold</string>
<key>CFBundleName</key><string>Agent CUA Probe</string></dict></plist>`,
  );
  const source = join(stage, 'Cold.swift');
  writeFileSync(
    source,
    `import AppKit
let app = NSApplication.shared
app.setActivationPolicy(.regular)
let dir = Bundle.main.bundleURL.deletingLastPathComponent()
try Data().write(to: dir.appendingPathComponent("launched-" + String(getpid())))
Timer.scheduledTimer(withTimeInterval: 0.1, repeats: true) { _ in
  if FileManager.default.fileExists(atPath: dir.appendingPathComponent("stop").path) {
    app.terminate(nil)
  }
}
Timer.scheduledTimer(withTimeInterval: 12, repeats: false) { _ in app.terminate(nil) }
app.run()`,
  );
  execFileSync('swiftc', [source, '-o', join(dir, 'MacOS', 'Cold')]);
  execFileSync('codesign', ['--force', '--sign', '-', '--identifier', id, join(stage, 'Cold.app')]);
  const base = 'apps/cua-helper/macos/';
  const runner = join(stage, 'runner');
  execFileSync('swiftc', [
    '-warnings-as-errors',
    base + 'DesktopPolicy.swift',
    base + 'ApplicationSelection.swift',
    'tests/e2e/cua/AccessProbe.swift',
    '-o',
    runner,
  ]);
  const result = execFileSync(runner, [stage, id], { encoding: 'utf8', timeout: 30000 });
  assert.match(result, /verified/);
});

// Exercise the exact QuickJS prelude used by both the plugin and stdio MCP.
// The synthetic dispatcher returns no real application data or handles.
async function bridge(dispatch) {
  const { readFileSync } = await import('node:fs');
  const { runInNewContext } = await import('node:vm');
  const source = readFileSync(
    new URL('../../../crates/adapters-cua/src/cua_bridge.rs', import.meta.url),
    'utf8',
  );
  const script = source.split('pub const CUA_JS_PRELUDE: &str = r#"')[1].split('"#;')[0];
  return runInNewContext(script + '\ncua', { tools: { cua: dispatch } }, { timeout: 500 });
}

test('CUA bridge passes exact launch scope, forwards blocked reads and never escalates', async () => {
  const calls = [];
  const caps = { platform: 'darwin', accessibility: false, screenRecording: false, methods: ['getApp'] };
  const cua = await bridge(({ method, params }) => {
    calls.push({ method, params });
    if (method === 'getCapabilities') return caps;
    if (method === 'getApp') return { appHandle: 'exact', launched: params.launchIfNeeded };
    throw new Error('permission check');
  });
  await assert.rejects(cua.getApp('org.App', { launchIfNeeded: true }), /control/);
  await assert.rejects(cua.getApp('org.App', { access: 'control', command: 'ignored' }), /INVALID_PARAMS/);
  await assert.rejects(
    cua.getApp('org.App', { access: 'control', launchIfNeeded: true }),
    /UNSUPPORTED_OPERATION/,
  );
  assert.ok(!calls.some((c) => c.method === 'getApp'));
  caps.launchIfNeeded = true;
  const app = await cua.getApp('org.App', { access: 'control', launchIfNeeded: true });
  assert.equal(app.launched, true);
  assert.equal(calls.find((c) => c.method === 'getApp').params.access, 'control');
  await assert.rejects(app.getWindows(), /permission check/);
  const win = await app.getWindow('first');
  caps.accessibility = true;
  await assert.rejects(win.getScreenshot(), /permission check/);
  await assert.rejects(win.getText(), /permission check/);
  await assert.rejects(win.click([0, 0]), /UNSUPPORTED_OPERATION/);
  assert.deepEqual(
    calls
      .filter((c) => ['listWindows', 'screenshot', 'getText', 'click'].includes(c.method))
      .map((c) => c.method),
    ['listWindows', 'screenshot', 'getText'],
  );
});

test('CUA bridge keeps incomplete observations visible and checks expected content on one write', async () => {
  const calls = [];
  const cua = await bridge(({ method, params }) => {
    if (method === 'getCapabilities') return { expectedField: true };
    if (method === 'getApp') return { appHandle: 'sample' };
    if (method === 'getState')
      return {
        snapshotId: 'fresh',
        truncated: true,
        observationStatus: 'limit',
        elements: [{ elementId: 'field', value: '30 × 1' }],
      };
    if (method === 'setValue' || method === 'invoke') calls.push({ method, params });
  });
  const win = await (await cua.getApp('org.App')).getWindow('one');
  const elements = await win.getElements();
  assert.equal(elements.truncated, true);
  assert.equal(elements.observationStatus, 'limit');
  assert.equal(JSON.stringify(elements), '[{"elementId":"field","value":"30 × 1"}]');
  await assert.rejects(win.invoke('clear', { expectedField: { elementId: 'field' } }), /INVALID_PARAMS/);
  const guard = { expectedField: { elementId: 'field', value: '30 × 1' } };
  await win.invoke('clear', guard);
  await win.setValue('field', '', guard);
  assert.equal(calls.length, 2);
  for (const { params } of calls) {
    assert.equal(params.snapshotId, 'fresh');
    assert.equal(params.expectedField.value, '30 × 1');
  }
});
