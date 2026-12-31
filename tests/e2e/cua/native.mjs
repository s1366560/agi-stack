// Opt in only. The unique fixture is the sole target of observation and input.
import assert from 'node:assert/strict';
import { writeFileSync } from 'node:fs';
import { fixture } from './probe.mjs';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { assertBinaryExists, waitUntil } from '../lib/env.mjs';
import { McpStdioClient } from '../lib/mcp_stdio.mjs';
import './access.mjs';
import './search.mjs';

const helper = resolve(process.env.AGISTACK_CUA_TEST_HELPER || 'target/debug/agistack-cua-helper');
const options = { skip: process.platform !== 'darwin' || !process.env.AGISTACK_CUA_TEST_HELPER };

test('macOS MCP and QuickJS observe and operate only the disposable AppKit window', options, async (t) => {
  const mcp = new McpStdioClient({ command: assertBinaryExists('cua-mcp'), args: ['--helper-bin', helper] });
  t.after(() => mcp.close());
  await mcp.initialize();
  const call = async (code, error, timeout_ms) => {
    const { result } = await mcp.callTool('cua_run_code', { code, timeout_ms });
    const text = result.content[0].text;
    if (error) {
      assert.equal(result.isError, true);
      assert.match(text, error);
      return;
    }
    if (result.isError) assert.fail(text.slice(0, 300));
    return JSON.parse(text).output.result;
  };
  const cold = performance.now();
  const caps = await call('return await cua.getCapabilities()');
  t.diagnostic(`First getCapabilities after MCP initialization: ${Math.round(performance.now() - cold)} ms`);
  assert.equal(caps.systemInput, false);
  assert.equal(caps.rootElementId, true);
  assert.equal(caps.captureRegion, true);
  assert.ok(['getText', 'scroll', 'show'].every((name) => caps.methods.includes(name)));
  assert.ok(caps.accessibility && caps.screenRecording, 'macOS Accessibility and Screen Recording required');
  const { id, state, select, child, change } = await fixture(t);
  const apps = await call(`return await cua.findApps("${id}")`);
  assert.deepEqual(
    apps.map((a) => a.pid),
    [child.pid],
  );
  assert.equal(await call(`return (await cua.listApps()).find(app=>app.id==="${id}").pid`), child.pid);
  assert.deepEqual(await call('return await tools.cua({method:"getHeldInputs"})'), { held: [] });
  assert.deepEqual(await call('return await tools.cua({method:"releaseHeldInputs"})'), { released: 0 });
  const listed = await call(
    select +
      `
    const rows = await app.listWindows();
    const first = rows.find(w => w.windowId === win.windowId);
    return {same:first.title === "AGI CUA Test" && first.windowId === win.windowId,
      fields:(await first.getElements()).filter(e=>e.canSetValue).length,
      methodsEnumerated:Object.keys(first).includes("getElements"),
      fromGetWindows:typeof windows[0].getElements};
  `,
  );
  assert.deepEqual(listed, { same: true, fields: 1, methodsEnumerated: false, fromGetWindows: 'function' });
  const shot = await call(select + 'return await win.getScreenshot()');
  // A second JS program may use the same session's original window once.
  const windowId = await call(select + 'return win.windowId');
  const resume = `const app = await cua.getApp("${id}"); const win = await app.getWindow("${windowId}");`;
  assert.equal(await call(resume + 'return (await win.getScreenshot()).width'), shot.width);
  const inputCapabilities = await call(resume + 'return await win.getInputCapabilities()');
  assert.equal(inputCapabilities.coordinateSpace, 'screenshot');
  assert.equal(inputCapabilities.screenshot, true);
  assert.ok(
    inputCapabilities.overlay &&
      inputCapabilities.keyboard.press &&
      inputCapabilities.keyboard.hold &&
      inputCapabilities.pointer.drag,
  );
  assert.deepEqual(inputCapabilities.pointer.buttons, ['left', 'right', 'middle']);
  const before = state();
  async function waitForInput(predicate, label) {
    try {
      await waitUntil(() => predicate(state()), { label, timeoutMs: 5000 });
    } catch (error) {
      const { pointerEvents, downs, clicks, drags, wheels, shortcuts } = state();
      t.diagnostic(JSON.stringify({ pointerEvents, downs, clicks, drags, wheels, shortcuts }));
      throw error;
    }
  }
  const canvas = `[120,${shot.height - 80}]`;
  const move = await call(resume + `return await win.mouseMove(${canvas})`);
  assert.equal(move.systemPointerMoved, false);
  assert.equal(move.effect, 'unverified');
  t.diagnostic(`Canvas before move: ${before.canvasSurface}. Helper reported overlay: ${move.overlayVisible}`);
  assert.deepEqual(move.virtualCursor, {
    x: 120,
    y: shot.height - 80,
    width: shot.width,
    height: shot.height,
  });
  await call(resume + `return await win.click(${canvas})`);
  await waitForInput((s) => s.downs === 1 && s.clicks === 1, 'background canvas click');
  await call(resume + 'return await win.click([280,165])', /screenshot_required/);
  const capture = resume + 'await win.getScreenshot();';
  await call(capture + `return await win.drag(${canvas}, [192,${shot.height - 80}])`);
  await waitForInput((s) => s.drags > 0 && s.clicks === 2, 'background canvas drag');
  await call(capture + `return await win.scroll({x:120,y:${shot.height - 80},deltaLinesY:1})`);
  await waitForInput((s) => s.wheels === 1, 'background wheel');
  await call(
    capture +
      `await win.mouseMove(${canvas}); await win.toggleMouse("left","down");
    await win.mouseMove([135,${shot.height - 80}]); return await win.toggleMouse("left","up")`,
  );
  await waitForInput((s) => s.downs === 3 && s.clicks === 3, 'released canvas drag');
  await call(resume + 'return await win.pressKey("F5", ["shift"])');
  await waitForInput((s) => s.shortcuts === 1, 'window-scoped shortcut');
  const held = await call(
    resume + 'await win.sendKeyEvent("Shift","down"); return await tools.cua({method:"getHeldInputs"})',
  );
  assert.equal(held.held.length, 1);
  assert.equal(held.held[0].windowId, windowId);
  assert.equal(held.held[0].code, 'Shift');
  assert.deepEqual(await call('return await tools.cua({method:"releaseHeldInputs"})'), { released: 1 });
  assert.deepEqual(await call('return await tools.cua({method:"getHeldInputs"})'), { held: [] });
  await call(resume + 'return await win.sendKeyEvent("Shift","down")');
  await call(resume + 'return await win.sendKeyEvent("Shift","up")');
  await call(resume + 'await win.sendKeyEvent("Shift","down"); throw new Error("aborted");', /aborted/i);
  assert.deepEqual(await call('return await tools.cua({method:"getHeldInputs"})'), { held: [] });
  // Run this opt-in test on an idle desktop.
  for (const key of ['pointerX', 'pointerY', 'frontmost']) assert.equal(state()[key], before[key], key);
  assert.equal(move.overlayVisible, true, 'unobscured AppKit fixture should display the virtual pointer');
  assert.equal(state().cursorSeen, true, 'WindowServer should show the cursor panel above the canvas');
  await change('secureFocus');
  const secure = await call(resume + 'return await win.getInputCapabilities()');
  assert.ok(!secure.keyboard.press && !secure.keyboard.hold && !secure.keyboard.text);
  await call(resume + 'return await win.pressKey("F5",["shift"])', /no_focus|invalid_element/i);
  await call(resume + 'return await win.typeText("blocked")', /no_focus|invalid_element/i);
  assert.equal(state().shortcuts, 1);
  await change('inputFocus');
  const image = Buffer.from(shot.dataUrl.split(',')[1], 'base64');
  assert.ok(shot.width >= 370 && shot.height >= 180 && image.length > 500);
  assert.equal(image.readUInt16BE(0), 0xffd8);
  t.diagnostic(`Screenshot ${shot.width}x${shot.height}, ${image.length} JPEG bytes`);
  const preview = await mcp.callTool('cua_run_code', { code: select + 'inspect(await win.getScreenshot())' });
  const [metadata, inline] = preview.result.content;
  assert.equal(inline?.type, 'image');
  assert.equal(inline.mimeType, 'image/jpeg');
  assert.equal(JSON.parse(metadata.text).output.inspected[0].contentIndex, 1);
  assert.ok(!metadata.text.includes('data:image'));
  const region = { x: 25, y: shot.height - 126, width: 300, height: 64 };
  const crop = JSON.stringify({ region });
  const partial = await call(select + `return await win.getScreenshot(${crop})`);
  assert.equal(partial.width, region.width);
  assert.equal(partial.height, region.height);
  // The first local Vision call initializes the recognizer in this helper.
  // Keep every subsequent read and all writes on the unmodified PTC budget.
  const ocrStart = performance.now();
  const ocr = await call(select + `return await win.getText(${crop})`, undefined, 30_000);
  t.diagnostic(`First window OCR (crop): ${Math.round(performance.now() - ocrStart)} ms`);
  assert.equal(ocr.width, shot.width);
  assert.equal(ocr.height, shot.height);
  assert.equal(ocr.truncated, false);
  assert.ok(ocr.lines.some((line) => line.text.includes('LANTERN')));
  for (const { bounds, confidence, elementId } of ocr.lines) {
    assert.equal(elementId, undefined);
    assert.ok(confidence >= 0 && confidence <= 1);
    assert.ok(bounds.x >= region.x && bounds.y >= region.y);
    assert.ok(bounds.width > 0 && bounds.x + bounds.width <= region.x + region.width);
    assert.ok(bounds.height > 0 && bounds.y + bounds.height <= region.y + region.height);
  }
  const warmStart = performance.now();
  const full = await call(select + 'return await win.getText()');
  t.diagnostic(`Second window OCR (full): ${Math.round(performance.now() - warmStart)} ms`);
  assert.ok(full.lines.some((line) => line.text.includes('LANTERN')));
  assert.doesNotMatch(JSON.stringify(full), /private-fixture-sentinel|SENSITIVE|data:image|elementId/i);
  for (const operation of [`win.getScreenshot(${crop})`, 'win.getText()']) {
    await call(
      select + `await win.getScreenshot(); await ${operation}; return await win.click([280,165])`,
      /screenshot_required/,
    );
  }
  await call(
    select + 'return await win.getText({region:{x:5000,y:0,width:100,height:100}})',
    /out_of_bounds|INVALID_PARAMS/i,
  );
  const tree = await call(select + 'return await win.getAccessibilityTree()');
  assert.doesNotMatch(tree, /LANTERN/);
  const observed = await call(
    select +
      `
    const target = {appHandle: app.appHandle, windowId: win.windowId};
    const state = await tools.cua({method: "getState", params: target});
    return {target,state};`,
  );
  assert.equal(observed.state.appHandle, observed.target.appHandle);
  assert.equal(observed.state.windowId, observed.target.windowId);
  assert.ok(observed.state.snapshotId);
  assert.match(tree, /CUA Apply/);
  assert.match(tree, /AXTextField.*setValue/);
  const fields = await call(select + 'return await win.getElements()');
  const input = fields.find((el) => el.role === 'AXTextField' && el.description === 'CUA Input');
  assert.ok(input?.elementId && input.canSetValue);
  assert.ok(fields.some((row) => row.elementId === input.parentId));
  const subtree = await call(
    select +
      `const first = await win.getSnapshot();
       const root = first.elements.find(e => e.canSetValue);
       const next = await win.getSnapshot({rootElementId:root.elementId});
       return { fresh: next.snapshotId !== first.snapshotId, rows:next.elements };`,
  );
  assert.ok(subtree.fresh && subtree.rows[0]?.canSetValue);
  assert.equal(subtree.rows[0].parentId, undefined);
  assert.ok(!subtree.rows.some((row) => row.title === 'CUA Apply'));
  const unchanged = await call(
    select + 'await win.getSnapshot(); return await win.getSnapshot({showDiff:true})',
  );
  assert.equal(unchanged.unchanged, true);
  assert.deepEqual(unchanged.delta, { added: [], updated: [], removed: [] });
  const wait = await call(select + 'return await win.waitForElement({title:"CUA Apply"})');
  assert.equal(wait.status, 'matched');
  assert.equal(wait.element.canPress, true);
  const incomplete = await call(
    select + 'return await win.waitForElement({title:"CUA Apply"},{maxElements:1})',
  );
  assert.equal(incomplete.status, 'incomplete');
  const limited = await call(select + 'return await win.getSnapshot({maxElements:1})');
  assert.equal(limited.truncated, true);
  assert.equal(limited.observationStatus, 'limit');
  assert.ok(fields.some((el) => el.title === 'CUA Apply' && el.canPress));
  assert.ok(!fields.some((el) => el.role === 'AXSecureTextField'));
  assert.doesNotMatch(JSON.stringify(fields), /private-fixture-sentinel/);
  await call(
    select +
      'const els = await win.getElements(); return await win.click(els.find(el => el.canSetValue).elementId)',
    /not_pressable/i,
  );
  assert.doesNotMatch(tree, /private-fixture-sentinel/);
  const find = `const tree = await win.getAccessibilityTree();
    const el = (label) => tree.split("\\n").find(l => l.includes(label)).match(/\\[([^\\]]+)\\]/)[1];`;
  const long = '文'.repeat(310);
  await call(select + find + 'return await win.setValue(el("CUA Input"),' + JSON.stringify(long) + ')');
  const clipped = await call(select + 'return (await win.getElements()).find(e=>e.canSetValue)');
  assert.equal(clipped.value, long.slice(0, 256));
  assert.equal(clipped.valueTruncated, true);
  assert.match(await call(select + 'return await win.getAccessibilityTree()'), /value truncated/);
  const setValue = select + find + 'return await win.setValue(el("CUA Input"),"中文 + Café 42")';
  assert.equal((await call(setValue)).effect, 'matched');
  await waitUntil(() => state().text === '中文 + Café 42', { label: 'AX value readback' });
  assert.equal((await call(setValue)).effect, 'unchanged');
  const actions = await call(select + find + 'return await win.listActions(el("CUA Apply"))');
  assert.ok(actions.includes('AXPress'));
  await call(
    select + find + 'await win.selectText(el("CUA Input"),"Café"); return await win.typeText("测试")',
  );
  await waitUntil(() => state().text === '中文 + 测试 42', { label: 'AX selection replacement' });
  const issued = await call(
    select +
      find +
      `const receipt = await win.invoke(el("CUA Apply"));
       const pending = await win.waitForElement({title:"Does not exist"},{timeoutMs:400});
       return {effect:receipt.effect,status:pending.status};`,
  );
  assert.deepEqual(issued, { effect: 'unverified', status: 'timeout' });
  await waitUntil(() => state().presses === 1, { label: 'AX button feedback' });
  await call(select + find + 'return await win.click(el("CUA check"))');
  await waitUntil(() => state().checked, { label: 'AX checkbox feedback' });
  const bar =
    select +
    'const bar=(await win.getElements()).find(el=>el.role==="AXScrollBar" && [el.title,el.description].includes("CUA scroll"));';
  const inspectBar = bar + 'return {bar,actions:await win.listActions(bar.elementId)}';
  const offered = await call(inspectBar);
  assert.equal(offered.bar.orientation, 'AXVerticalOrientation');
  assert.ok(offered.bar.canIncrement && offered.bar.canDecrement && offered.bar.canShowMenu);
  const expected = ['AXDecrement', 'AXIncrement', 'AXShowMenu'];
  if (offered.bar.canPress) expected.push('AXPress');
  assert.deepEqual(offered.actions.sort(), expected.sort());
  await call(bar + 'return await win.performAction(bar.elementId,"AXConfirm")', /unsupported/i);
  const step = await call(bar + 'return await win.scroll({elementId:bar.elementId,deltaLinesY:1})');
  assert.equal(step.effect, 'matched');
  await waitUntil(() => state().position === 1, { label: 'AX vertical scroll feedback' });
  await call(bar + 'return await win.scroll({elementId:bar.elementId,deltaLinesX:1})', /unsupported/i);
  await call(bar + 'return await win.scroll({elementId:bar.elementId,deltaLinesY:-1})');
  await waitUntil(() => state().position === 0, { label: 'AX reverse scroll feedback' });
  await call(bar + 'return await win.performAction(bar.elementId,"AXShowMenu")');
  await waitUntil(() => state().menus === 1, { label: 'AX menu feedback' });
  const screenshots = process.env.AGISTACK_CUA_UI_SCREENSHOTS;
  if (screenshots) {
    const frame = await call(select + 'return await win.getScreenshot()');
    writeFileSync(join(screenshots, 'fixture.jpg'), Buffer.from(frame.dataUrl.split(',')[1], 'base64'));
  }
  await call(
    select +
      find +
      'const old=el("CUA Apply"); await win.getAccessibilityTree(); return await win.invoke(old)',
    /stale_element/i,
  );
  await call(select + find + 'return await win.selectItem(el("CUA Apply"))', /unsupported|not_selectable/i);
  const unsupported = [
    'app.launch()',
    'app.activate()',
    'app.show()',
    'win.getActionSchema("AXPress")',
    'win.performAction(el("CUA Apply"),"AXPress")',
    'win.scroll({elementId:el("CUA Apply"),deltaLinesY:1})',
    'win.paste("not pasted")',
    'app.pressKey("A")',
  ];
  for (const operation of unsupported) {
    try {
      await call(select + find + 'return await ' + operation, /unsupported|not supported/i);
    } catch (error) {
      throw new Error(operation + ' did not report unsupported', { cause: error });
    }
  }
  assert.ok(caps.methods.includes('waitForElement'));
  for (const method of [
    'getInputCapabilities',
    'mouseMove',
    'toggleMouse',
    'drag',
    'pressKey',
    'sendKeyEvent',
  ]) {
    assert.ok(caps.methods.includes(method), method);
  }
  await call(select + 'return await win.sendKeyEvent("A","up")', /not held|unsupported/i);
  t.diagnostic(
    `Advertised methods: ${caps.methods.join(', ')}. Rejected ${unsupported.length} unsupported operations.`,
  );
  const click = select + 'await win.getScreenshot();';
  await call(click + 'return await win.click([280,165])');
  await waitUntil(() => state().presses === 2, { label: 'absolute coordinate press' });
  await call(click + 'return await win.click([736,781],{relative:true})');
  await waitUntil(() => state().presses === 3, { label: 'relative coordinate press' });
  await call(click + 'return await win.click([5000,5000])', /out_of_bounds/i);
  await call(select + 'return await win.click([280,165])', /screenshot_required/);
  await call(select + 'return await win.mouseMove([5,5])', /screenshot_required/i);
  await call(select + 'return await win.drag([1,1],[2,2])', /screenshot_required/i);
  await call(click + `return await win.click([180,${shot.height - 148}])`, /ambiguous_hit/);
  await call(click + `return await win.drag(${canvas},[120,${shot.height - 148}])`, /ambiguous_hit/);
  await call(select + 'return await win.click([280,165],{useSystemInput:true})', /SYSTEM_INPUT_BLOCKED/);
  const tiny = await call(select + 'return await win.getAccessibilityTree({maxElements:1})');
  assert.equal(tiny.split('\n').length, 1);
  assert.match(tree, /AXSecureTextField .redacted./);
  const measure = async (label, count, operation) => {
    const latencies = [];
    for (let n = 0; n < count; n++) {
      const start = performance.now();
      await operation();
      latencies.push(performance.now() - start);
    }
    latencies.sort((a, b) => a - b);
    const quantile = (q) => latencies[Math.ceil(q * count) - 1].toFixed(1);
    t.diagnostic(`${label} (n=${count}) p50 ${quantile(0.5)}, p95 ${quantile(0.95)}, max ${quantile(1)} ms`);
  };
  await measure('getApp + getWindows + AX', 30, async () => {
    assert.match(await call(select + 'return await win.getAccessibilityTree()'), /测试 42/);
  });
  await measure('getApp + getWindows + screenshot', 20, async () => {
    const frame = await call(select + 'return await win.getScreenshot()');
    assert.ok(
      frame.width === shot.width &&
        frame.height === shot.height &&
        frame.dataUrl.startsWith('data:image/jpeg;base64,'),
    );
  });
  const first = await call(select + 'return app.appHandle');
  for (let n = 0; n < 13; n++) {
    await call(`for(let i=0;i<10;i++) await tools.cua({method:"getApp",params:{selector:"${id}"}});`);
  }
  await call(
    `return await tools.cua({method:"listWindows",params:{appHandle:"${first}"}})`,
    /INVALID_APP_HANDLE/,
  );
  const handle = await call(select + 'return app.appHandle');
  assert.equal((await mcp.callTool('cua_reset', {})).result.isError, false);
  await call(resume + 'return await win.getScreenshot()', /invalid_window/i);
  await call(
    `return await tools.cua({method:"listWindows",params:{appHandle:"${handle}"}})`,
    /INVALID_APP_HANDLE/,
  );
  assert.match(await call(select + 'return await win.getAccessibilityTree()'), /CUA Apply/);
  const target = await call(click + 'return {appHandle:app.appHandle,windowId:win.windowId}');
  const stale = await call(
    select +
      `const params = { appHandle: app.appHandle, windowId: win.windowId, details: true };
       const state = await tools.cua({ method: 'getState', params });
       const button = state.elements.find(e => e.title === 'CUA Apply');
       return {appHandle:app.appHandle,windowId:win.windowId,snapshotId:state.snapshotId,elementId:button.elementId};`,
  );
  await change('renamed');
  await call(`return await tools.cua({method:"invoke",params:${JSON.stringify(stale)}})`, /stale_element/i);
  const params = JSON.stringify({ ...target, x: 280, y: 165 });
  await call(`return await tools.cua({method:"click",params:${params}})`, /stale_window/i);
  // Check a disabled control in isolation. Once two windows share a frame,
  // capture must reject the window before any hit testing can take place.
  await change('disabled');
  const disabled = await call(inspectBar);
  assert.ok(!disabled.bar.canIncrement && !disabled.bar.canDecrement && !disabled.bar.canShowMenu);
  assert.deepEqual(disabled.actions, []);
  await call(bar + 'return await win.scroll({elementId:bar.elementId,deltaLinesY:1})', /unsupported/i);
  await call(bar + 'return await win.performAction(bar.elementId,"AXShowMenu")', /unsupported/i);
  const renamed = select + find + 'const button=el("Different Action");';
  assert.deepEqual(await call(renamed + 'return await win.listActions(button)'), []);
  await call(renamed + 'return await win.invoke(button)', /not_pressable/i);
  await call(click + 'return await win.click([280,165])', /ambiguous_hit/);
  await change('overlap');
  const blocked = await call(select + 'return await win.getInputCapabilities()');
  assert.ok(!blocked.pointer.move && !blocked.keyboard.press && !blocked.overlay);
  await call(
    select + 'return await win.pressKey("F5",["shift"])',
    /invalid_window|stale_window|unsupported/i,
  );
  assert.equal(state().shortcuts, 1);
  await call(select + 'return await win.getScreenshot()', /ambiguous_window/i);
  await call(select + 'return await win.getText()', /ambiguous_window/i);
  await change('minimized');
  await waitUntil(() => state().minimized, { label: 'fixture minimize' });
  await call(select + 'return await win.getScreenshot()', /invalid_window|ambiguous_window/i);
  const restore = await call(select + 'return await win.show()');
  assert.equal(restore.dispatched, true);
  assert.equal(restore.systemPointerMoved, false);
  await waitUntil(() => !state().minimized, { label: 'AX window restore' });
  assert.equal((await call(select + 'return await win.show()')).effect, 'unchanged');
  await waitUntil(
    async () => (await call(select + 'return (await win.getScreenshot()).width')) === shot.width,
    { label: 'unique visible fixture after AppKit restore' },
  );
  assert.equal(state().menus, 1);
  assert.equal(state().position, 0);
  assert.equal(state().presses, 3);
});

test(
  'signed desktop plugin gates actual native operations via host and agent session',
  options,
  async (t) => {
    const { signedPackages } = await import('../lib/signed_packages.mjs');
    const { startHost } = await import('../lib/host_process.mjs');
    const { startMockLlm } = await import('../lib/mock_llm.mjs');
    const { approveFixtureTools, extractToolResultText, findToolResults } = await import('../lib/scenario_helpers.mjs');
    const kit = signedPackages();
    const mock = await startMockLlm();
    let host;
    t.after(async () => {
      await host?.stop();
      await mock.close();
      kit.cleanup();
    });
    delete kit.options.env.AGISTACK_CUA_HELPER_BIN;
    host = await startHost(kit.options);
    await kit.install(host, ['cua', 'llm-router', 'agent-runtime']);
    const base = '/api/v1/p/agistack.cua';
    const get = (path) => host.json('GET', base + path);
    const post = (path, json) => host.json('POST', base + path, { json });
    const status = await get('/status');
    assert.ok(status.mounted && status.connected);
    const sys = await get('/access/system');
    assert.equal(sys.supports_system_input, false);
    assert.equal(sys.accessibility, 'granted');
    assert.equal(sys.screen_recording, 'granted');
    assert.equal((await get('/access/system-input')).blocked, true);
    assert.equal((await host.request('GET', base + '/access/system', { auth: 'none' })).status, 401);
    assert.equal(
      (
        await host.request('POST', base + '/access/decision', {
          json: { id: 'com.apple.Passwords', decision: 'always_allow' },
        })
      ).status,
      403,
    );
    assert.equal((await host.configureMockLlm(mock)).ok, true);
    const { id, state, select } = await fixture(t);
    // Keep real approval enforcement. The fixture confirms only the exact
    // tool calls it queued for this isolated session.
    const send = async (sessionId, message, calls) => {
      const [turn] = await Promise.all([
        host.json('POST','/api/v1/p/agistack.agent-runtime/sessions/'+sessionId+'/messages',{
          json:{message}, timeoutMs:60000,
        }),
        approveFixtureTools(host,sessionId,calls),
      ]);
      return turn;
    };
    let index = 0;
    const run = async (code, error, check, existingSession) => {
      const callId = 'cua-call-' + ++index;
      const { session_id } = existingSession ?? (await host.createSession({ title: callId }));
      const session = '/api/v1/p/agistack.agent-runtime/sessions/' + session_id;
      mock.clearQueue();
      mock.enqueueTurns([
        { toolCalls: [{ id: callId, name: 'cua_run_code', arguments: { code } }] },
        { text: 'done' },
      ]);
      await send(session_id,'Test isolated Computer Use fixture.',[[callId,'cua_run_code']]);
      const events = await host.json('GET', session + '/events');
      const result = findToolResults(events, callId)[0];
      const text = extractToolResultText(result);
      assert.equal(result?.is_error, !!error, text.slice(0, 300));
      if (error) assert.match(text, error);
      if (check) check(result);
      return text;
    };
    const press =
      select +
      `
    const tree = await win.getAccessibilityTree();
    const row = tree.split("\\n").find(l=>l.includes("CUA Apply"));
    const result = await win.invoke(row.match(/\\[([^\\]]+)\\]/)[1]);
    return result.dispatched ? "fixture-invoked" : "failed";`;
    await run(press, /APP_CONSENT_REQUIRED/);
    assert.equal(state().presses, 0);
    assert.equal((await post('/access/decision', { id, decision: 'always_allow' })).grants[0].id, id);
    // The real model first confused a bundle ID with an appHandle. A later
    // program clicked a text field. Both rejections predate any native write.
    const recovery = await host.createSession({ title: 'Recover from invalid controls' });
    const path = '/api/v1/p/agistack.agent-runtime/sessions/' + recovery.session_id;
    const fieldClick =
      select +
      'const fields = await win.getElements(); return await win.click(fields.find(f=>f.canSetValue).elementId)';
    const write =
      select +
      'const fields = await win.getElements(); await win.setValue(fields.find(f=>f.canSetValue).elementId,"recovered");';
    mock.clearQueue();
    mock.enqueueTurns([
      {
        toolCalls: [
          { id: 'bad-handle', name: 'cua', arguments: { method: 'getState', params: { appHandle: id } } },
        ],
      },
      { toolCalls: [{ id: 'not-pressable', name: 'cua_run_code', arguments: { code: fieldClick } }] },
      { toolCalls: [{ id: 'fixed', name: 'cua_run_code', arguments: { code: write } }] },
      { text: 'recovered' },
    ]);
    const turn = await send(recovery.session_id,'Repair the rejected actions.',[
      ['bad-handle','cua'],['not-pressable','cua_run_code'],['fixed','cua_run_code'],
    ]);
    assert.equal(turn.reason, 'completed');
    const resultLog = findToolResults(await host.json('GET', path + '/events'));
    assert.deepEqual(
      resultLog.map((r) => r.is_error),
      [true, true, false],
    );
    assert.match(extractToolResultText(resultLog[0]), /INVALID_APP_HANDLE/);
    assert.match(extractToolResultText(resultLog[1]), /not_pressable/);
    await waitUntil(() => state().text === 'recovered', { label: 'corrected input' });
    // Once a program actually mutated the window it must not automatically replay.
    mock.clearQueue();
    const interrupted = write.replace('"recovered"', '"verify-once"') + 'throw new Error("after-write");';
    mock.enqueueTurns([
      { toolCalls: [{ id: 'partial-write', name: 'cua_run_code', arguments: { code: interrupted } }] },
      { text: 'unexpected' },
    ]);
    const unknown = await send(recovery.session_id,'Simulate failure after write.',[
      ['partial-write','cua_run_code'],
    ]);
    const unconfirmed = findToolResults(await host.json('GET', path + '/events'), 'partial-write');
    assert.equal(unconfirmed.length, 1);
    assert.equal(unconfirmed[0].error?.effect, 'unknown');
    assert.equal(unconfirmed[0].error?.code, 'CUA_OUTCOME_UNKNOWN');
    assert.equal(unknown.reason, 'error');
    await waitUntil(() => state().text === 'verify-once', { label: 'single write before the interrupted script' });
    assert.match(await run(press), /fixture-invoked/);
    await waitUntil(() => state().presses === 1, { label: 'native feedback from installed plugin' });
    const handle = (await run(select + 'return app.appHandle')).match(/[0-9a-fA-F-]{36}/)?.[0];
    assert.ok(handle);
    await run(
      `return await tools.cua({method:"listWindows",params:{appHandle:"${handle}"}})`,
      /INVALID_APP_HANDLE/,
    );
    const visionSession = await host.createSession({ title: 'CUA screenshot and click' });
    const observe =
      select + 'inspect(await win.getScreenshot()); return "capture:" + app.appHandle + ":" + win.windowId';
    const screenshotText = await run(
      observe,
      null,
      (result) => {
        const media = result.content.filter((block) => block.kind === 'image_ref');
        assert.equal(media.length, 1, 'expected a real image in the tool result');
        assert.equal(media[0].mime_type, 'image/jpeg');
        assert.ok(media[0].media_id && !media[0].media_id.startsWith('data:'));
      },
      visionSession,
    );
    assert.ok(!screenshotText.includes('base64,'));
    const parts = mock.requests.at(-1).body.messages.flatMap((msg) => msg.content);
    const url = parts.find((part) => part.type === 'image_url')?.image_url.url;
    assert.ok(
      url?.startsWith('data:image/jpeg;base64,/9j/') && url.length > 500,
      'next local model request must include the hydrated JPEG',
    );
    const target = screenshotText.match(/capture:([0-9a-fA-F-]{36}):([0-9a-fA-F-]{36})/);
    assert.ok(target, 'screenshot must be accompanied by the selected window handles');
    const params = { appHandle: target[1], windowId: target[2], x: 280, y: 165 };
    const click = `return await tools.cua({method:"click",params:${JSON.stringify(params)}})`;
    await run(click, null, null, visionSession);
    await waitUntil(() => state().presses === 2, { label: 'same-session click after image delivery' });
    await run(click, /screenshot_required/i, null, visionSession);
    const before = (await get('/status')).active_sessions;
    const deleted = await host.json(
      'DELETE',
      '/api/v1/p/agistack.agent-runtime/sessions/' + visionSession.session_id,
    );
    assert.equal(deleted.deleted, true);
    await waitUntil(async () => (await get('/status')).active_sessions === before - 1, {
      label: 'deleted session releases its own CUA handles',
    });
    const reused = await host.createSession({ session_id: visionSession.session_id, title: 'Reused ID' });
    assert.equal(reused.session_id, visionSession.session_id);
    await run(click, /INVALID_APP_HANDLE/, null, reused);
    assert.equal((await post('/access/revoke', { id })).revoked, true);
    await run(press, /APP_CONSENT_REQUIRED/);
    assert.equal((await post('/access/decision', { id, decision: 'always_deny' })).refusals[0].id, id);
    await run(press, /APP_ACCESS_DENIED/);
    assert.equal((await post('/access/retry-approval', { id })).cleared, true);
    assert.equal(state().presses, 2);
    assert.equal((await get('/access/applications')).grants.length, 0);
  },
);
