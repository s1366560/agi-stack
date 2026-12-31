// Use a unique title and a separate user-data-dir. The AX driver must find
// exactly the single window owned by this process or perform no action.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { randomUUID } from 'node:crypto';
import { mkdtempSync, realpathSync, rmSync, writeFileSync } from 'node:fs';
import { createRequire } from 'node:module';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { pathToFileURL } from 'node:url';
import { assertBinaryExists, REPO_ROOT } from '../lib/env.mjs';
import { McpStdioClient } from '../lib/mcp_stdio.mjs';
import { native } from './native_transport.mjs';

const helper = process.env.AGISTACK_CUA_TEST_HELPER;
const mac = process.platform === 'darwin' && !!helper;

async function createSearchApp(stage, title) {
  const web = createRequire(join(REPO_ROOT, 'apps/web/package.json'));
  const desktop = createRequire(join(REPO_ROOT, 'apps/desktop/package.json'));
  const { build } = await import(pathToFileURL(web.resolve('vite')).href);
  const { _electron } = web('playwright-core');
  const bundle = join(stage, 'Test.app');
  const id = 'org.agistack.Search.' + randomUUID();
  const executablePath = join(bundle, 'Contents/MacOS/Electron');
  execFileSync('cp', ['-cR', resolve(desktop('electron'), '../../..'), bundle]);
  execFileSync('plutil', [
    '-replace',
    'CFBundleIdentifier',
    '-string',
    id,
    join(bundle, 'Contents/Info.plist'),
  ]);
  execFileSync('codesign', ['--force', '--sign', '-', '--identifier', id, bundle]);
  const html = join(stage, 'search.html');
  writeFileSync(
    html,
    `<!DOCTYPE html><meta charset="utf-8"><title>${title}</title>
    <main id="root"></main><script type="module" src="./search.jsx"></script>`,
  );
  writeFileSync(
    join(stage, 'search.jsx'),
    `
    import React, {useState, useEffect} from 'react';
    import {createRoot} from 'react-dom/client';
    function Search(){
      const [value, setValue] = useState("");
      const [active, setActive] = useState("");
      const [changes, setChanges] = useState(0);
      const [presses, setPresses] = useState(0);
      useEffect(() => {
        const timer = setTimeout(() => setActive(value), 140);
        return () => clearTimeout(timer);
      }, [value]);
      const sum = /^(\\d+)\\+(\\d+)$/.exec(active);
      const result = sum ? String(Number(sum[1]) + Number(sum[2])) :
        active === "模型" ? "filtered" : "all items";
      return <section data-count={changes} data-presses={presses}>
        <input aria-label="Search CUA" value={value} onChange={e=>{
          setValue(e.target.value);
          setChanges(n => n+1);
        }}/>
        <button onClick={()=>setPresses(n => n+1)}>{result}</button>
      </section>;
    }
    createRoot(document.getElementById('root')).render(<Search/>);`,
  );
  await build({
    configFile: false,
    root: stage,
    base: './',
    logLevel: 'error',
    resolve: { alias: { 'react-dom/client': web.resolve('react-dom/client'), react: web.resolve('react') } },
    build: { rollupOptions: { input: html } },
  });
  const main = join(stage, 'main.cjs');
  writeFileSync(
    main,
    `
    const {app, BrowserWindow} = require("electron");
    let win;
    app.whenReady().then(async()=>{
      app.setAccessibilitySupportEnabled(false);
      win = new BrowserWindow({width:520,height:220,show:false,
        webPreferences:{sandbox:true,contextIsolation:true,nodeIntegration:false}});
      await win.loadFile('dist/search.html');
      win.showInactive();
    });
    app.on('window-all-closed', () => app.quit());`,
  );
  const { PATH, TMPDIR, LANG } = process.env;
  const app = await _electron.launch({
    executablePath,
    args: [main, '--user-data-dir=' + join(stage, 'profile')],
    cwd: stage,
    env: { HOME: stage, PATH, TMPDIR, LANG },
  });
  return { app, id };
}

test('Electron controlled search verifies filtering, restoration and delayed 123+456 results with one write each', {
  skip: !mac,
  timeout: 90000,
}, async (t) => {
  const stage = mkdtempSync(join(realpathSync(tmpdir()), 'agistack-cua-search-'));
  let app, mcp;
  t.after(async () => {
    await mcp?.close();
    await app?.close();
    rmSync(stage, { recursive: true, force: true });
  });
  const title = 'CUA Search ' + randomUUID();
  const created = await createSearchApp(stage, title);
  app = created.app;
  const page = await app.firstWindow();
  await page.locator('input').waitFor();
  const send = await native(t, resolve(helper));
  const selector = created.id;
  const [candidate] = await send('findApps', { query: selector, installed: true });
  assert.equal(candidate.pid, app.process().pid);
  const identity = candidate.identity;
  assert.match(identity, /^[a-f0-9]{64}$/);
  const view = await send('getApp', { selector });
  assert.equal(view.rendererAccessibilityRequested, false);
  assert.equal(view.identity, identity);
  await assert.rejects(
    send('getApp', { selector, access: 'control', identity: '0'.repeat(64) }),
    /target_access_denied/,
  );
  const windows = await send('listWindows', { appHandle: view.appHandle });
  assert.equal(windows.length, 1);
  assert.equal(windows[0].title, title);
  const state = await send('getState', {
    appHandle: view.appHandle,
    windowId: windows[0].windowId,
    details: true,
  });
  const control = await send('getApp', { selector, access: 'control', identity });
  if (state.elements.some((x) => x.role === 'AXWebArea')) {
    assert.equal(control.rendererAccessibilityRequested, false);
  }
  const again = await send('getApp', { selector, access: 'control', identity });
  assert.equal(again.rendererAccessibilityRequested, false);
  t.diagnostic(
    `Initial renderer state ${state.observationStatus ?? 'complete'}, requested ${control.rendererAccessibilityRequested}`,
  );
  mcp = new McpStdioClient({
    command: assertBinaryExists('cua-mcp'),
    args: ['--helper-bin', resolve(helper)],
  });
  await mcp.initialize();
  const run = async (code, error) => {
    const { result } = await mcp.callTool('cua_run_code', { code });
    if (error) {
      assert.ok(result.isError, result.content[0].text.slice(0, 300));
      assert.match(result.content[0].text, error);
      return;
    }
    assert.ok(!result.isError, result.isError ? result.content[0].text.slice(0, 240) : '');
    return JSON.parse(result.content[0].text).output.result;
  };
  const id = JSON.stringify(created.id);
  const select = `
      const matches=(await cua.findApps(${id})).filter(app=>app.bundleId===${id});
      if(matches.length!==1 || matches[0].pid!==${app.process().pid}) throw Error('test process not unique: '+matches.length);
      const app = await cua.getApp(${id},{access:'control'});
      const wins = (await app.getWindows()).filter(w=>w.title===${JSON.stringify(title)});
      if(wins.length!==1) throw Error('test window unavailable');
      const win = wins[0];`;
  const cases = [
    ['', '模型', 'filtered', 1],
    ['模型', '', 'all items', 2],
    ['', '123+456', '579', 3],
    ['123+456', '', 'all items', 4],
  ];
  for (const [before, value, result, changes] of cases) {
    const receipt = await run(
      select +
        `
        const find = await win.waitForElement({role:'AXTextField',value:${JSON.stringify(before)}});
        if(find.status!=='matched') throw Error('search box '+find.status);
        const elementId=find.element.elementId;
        const write=await win.setValue(elementId,${JSON.stringify(value)},{
          expectedField:{elementId,value:${JSON.stringify(before)}}
        });
        const field=await win.waitForElement({role:'AXTextField',value:${JSON.stringify(value)}});
        const view=await win.waitForElement({role:'AXButton',title:${JSON.stringify(result)}});
        return {effect:write.effect,field:field.status,view:view.status,readback:view.element?.title};
      `,
    );
    assert.deepEqual(receipt, { effect: 'matched', field: 'matched', view: 'matched', readback: result });
    assert.equal(await page.locator('input').inputValue(), value);
    assert.equal(await page.locator('button').textContent(), result);
    assert.equal(await page.locator('section').getAttribute('data-count'), String(changes));
  }
  // The user edited the same field while consent was pending. Neither a
  // direct overwrite nor a guarded button press may reuse the old state.
  const original = await run(
    select +
      `
      const s = await win.getSnapshot();
      return {appHandle:app.appHandle,windowId:win.windowId,snapshotId:s.snapshotId,
        elementId:s.elements.find(e=>e.canSetValue).elementId};
    `,
  );
  await page.locator('input').fill('30 × 1');
  await page.waitForFunction(() => document.querySelector('section').dataset.count === '5');
  await run(
    `return await tools.cua({method:'setValue',params:{
      ...${JSON.stringify(original)},value:""
    }})`,
    /stale_element/i,
  );
  await run(
    select +
      `
      const s=await win.getSnapshot();
      const expectedField={elementId:s.elements.find(e=>e.canSetValue).elementId,value:""};
      return await win.invoke(s.elements.find(e=>e.title==="all items").elementId,{expectedField});
    `,
    /stale_element/i,
  );
  assert.equal(await page.locator('input').inputValue(), '30 × 1');
  assert.equal(await page.locator('section').getAttribute('data-presses'), '0');
});
