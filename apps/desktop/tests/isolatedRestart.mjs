// Run with the local Host, a production Web build and the compiled Electron shell.
// Only this test's temporary profile and its own renderer are used.
import test from 'node:test';
import assert from 'node:assert/strict';
import { join } from 'node:path';
import { REPO_ROOT, waitUntil } from '../../../tests/e2e/lib/env.mjs';
import { startHost } from '../../../tests/e2e/lib/host_process.mjs';
import { signedPackages } from '../../../tests/e2e/lib/signed_packages.mjs';
import { launchSignedDesktop } from '../../../tests/e2e/lib/signed_ui_surfaces.mjs';
import { chat, sessionList } from '../../../tests/e2e/lib/plugin_frames.mjs';

test('isolated native menu follows the view, recovers the renderer and restores a saved draft without sending', {timeout:180000},async t=>{
  const kit=signedPackages();
  t.after(kit.cleanup);
  const seed=await startHost(kit.options);
  const id='native-menu';
  try {
    await kit.install(seed,['llm-router','agent-runtime','dev-workspace','orchestration']);
    await seed.createSession({session_id:id,title:'Menu test'});
  } finally { await seed.stop({keepDirs:true}); }
  const app=await launchSignedDesktop(kit,process.env.AGISTACK_WEB_DIST??join(REPO_ROOT,'apps/web/dist'));
  try {
    const page=await app.firstWindow();
    const command=(id,click=false)=>app.evaluate(({Menu},{id,click})=>{
      const item=Menu.getApplicationMenu()?.getMenuItemById(id);
      if (item?.enabled && click) item.click();
      return item?.enabled ?? null;
    },{id,click});
    const select=async()=>{
      await page.getByTestId('nav-view-agistack.agent-runtime:chat').click();
      await sessionList(page).getByTestId('session-item-'+id).locator('.ws-session-main').click();
      await chat(page).locator('[data-session-id="'+id+'"]').first().waitFor();
    };
    await select();
    await waitUntil(()=>command('new-session'),{label:'session menu enabled'});
    assert.equal(await command('workspace-open'),true);
    assert.equal(await command('update-restart'),null);
    // Exercise the real preload and the page's read-only restart checks.
    // There is no pending install and the main process ignores this test ID.
    const terminals='/agistack.dev-workspace/terminals';
    const probes=[[terminals,null],[terminals,id],['/agistack.orchestration/jobs',id]]
      .map(([path,scope])=>page.waitForResponse(response=>{
      const url=new URL(response.url());
      return url.pathname.endsWith(path) &&
        url.searchParams.get('session_id')===scope;
    },{timeout:10000}));
    await app.evaluate(({BrowserWindow})=>BrowserWindow.getAllWindows()[0].webContents
      .send('desktop:restart-inspect','read-only-test'));
    assert.deepEqual((await Promise.all(probes)).map(response=>response.status()),[200,200,200]);
    const draft='Keep this local note';
    const editor=chat(page).locator('.composer-textarea');
    await editor.fill(draft);
    await command('open-settings',true);
    await page.getByTestId('settings-modal').waitFor();
    await waitUntil(async()=>await command('new-session')===false,{label:'session action disabled in settings'});
    assert.equal(await command('workspace-open'),false);
    await command('open-settings',true);
    await page.getByTestId('settings-modal').waitFor({state:'detached'});
    await waitUntil(()=>command('new-session'),{label:'session menu restored'});
    assert.equal(await editor.inputValue(),draft);
    const before=await page.evaluate(()=>window.agistackDesktop.getInfo());
    // The old Playwright page remains marked as crashed even after the
    // BrowserWindow reloads. Read the replacement document from Electron.
    const old=await app.evaluate(({BrowserWindow})=>{
      const tab=BrowserWindow.getAllWindows()[0].webContents;
      const pid=tab.getOSProcessId();
      tab.forcefullyCrashRenderer();
      return pid;
    });
    await waitUntil(async()=>app.evaluate(({BrowserWindow,Menu},old)=>{
      const tab=BrowserWindow.getAllWindows()[0].webContents;
      return !tab.isCrashed() && tab.getOSProcessId()!==old && !!Menu.getApplicationMenu()?.getMenuItemById('new-session')?.enabled;
    },old),{label:'new renderer rebinds the native menu',timeoutMs:30000});
    const after=await app.evaluate(({BrowserWindow})=>BrowserWindow.getAllWindows()[0].webContents
      .executeJavaScript('window.agistackDesktop.getInfo()'));
    assert.equal(before.hostUrl,after.hostUrl);
    const frames=source=>app.evaluate(async({BrowserWindow},source)=>{
      const tab=BrowserWindow.getAllWindows()[0].webContents;
      return Promise.all(tab.mainFrame.framesInSubtree.map(frame=>frame.executeJavaScript(source).catch(()=>null)));
    },source);
    await waitUntil(async()=>(await frames("!!document.querySelector('[data-testid=session-item-native-menu] .ws-session-main')")).some(Boolean),
      {label:'session list restored'});
    await frames("document.querySelector('[data-testid=session-item-native-menu] .ws-session-main')?.click()");
    await waitUntil(async()=>(await frames("document.querySelector('.composer-textarea')?.value")).includes(draft),
      {label:'editor restored'});
    const timeline=await frames("document.querySelector('[data-testid=agent-timeline]')?.textContent");
    assert.equal(timeline.some(text=>text?.includes(draft)),false);
  } finally {await app.close();}
});
