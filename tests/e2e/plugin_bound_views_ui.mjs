// A package can change only its binding while retaining both local views,
// the old command and the old launcher. The old view deliberately fails if
// selected. The new view renders the shipped component in the real sandbox.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {mkdirSync,readFileSync,renameSync,writeFileSync} from 'node:fs';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import test from 'node:test';
import {REPO_ROOT,waitUntil} from './lib/env.mjs';
import {startHost} from './lib/host_process.mjs';
import {assertGuestBoundary,botSurfaces,chat,clickGuestControl} from './lib/plugin_frames.mjs';
import {installLocalPluginAndWait,registerCleanup} from './lib/scenario_helpers.mjs';
import {signedPackages,releaseTimeout,packTimeout} from './lib/signed_packages.mjs';

const {chromium}=createRequire(join(REPO_ROOT,'apps/web/package.json'))('playwright-core');
const web=process.env.AGISTACK_WEB_DIST ?? join(REPO_ROOT,'apps/web/dist');

function switchKey(kit,id,key) {
  const dir=join(kit.stage,id);
  mkdirSync(dir);
  execFileSync('tar',['-xzf',kit.pack(id),'-C',dir,'agistack-plugin.json','backend','locale','ui']);
  const file=join(dir,'agistack-plugin.json');
  const manifest=JSON.parse(readFileSync(file,'utf8'));
  delete manifest.artifact_hashes;
  delete manifest.sdk_api_version;
  const {binding,views}=manifest.ui;
  const original=views.find(view=>view.id===binding.key);
  const entry=join(dir,original.entry);
  renameSync(entry,join(dir,'ui','original.mjs'));
  writeFileSync(entry,`
    import {agistackUi as ui} from './original.mjs';
    export * from './original.mjs';
    export {default} from './original.mjs';
    export const agistackUi={...ui,views:{...ui.views,
      ${JSON.stringify(key)}:ui.views[${JSON.stringify(binding.key)}],
      ${JSON.stringify(binding.key)}:()=>{throw Error('obsolete binding selected');}
    }};
  `);
  views.push({...original,id:key,title:key,order:original.order+1});
  binding.key=key;
  writeFileSync(file,JSON.stringify(manifest));
  return kit.pack(id,dir,{prebuilt:true});
}

test('signed Agent and Bot bindings choose the live view even when both keys are present',
  {timeout:releaseTimeout(360000,3)},async t=>{
    const publisher=process.env.AGISTACK_E2E_PUBLISHER_BIN;
    const kit=signedPackages(publisher ? {
      cli:(...args)=>execFileSync(publisher,args,{stdio:'pipe',timeout:packTimeout(args[0])}),
    } : {});
    const cleanup=registerCleanup(t);
    cleanup.add(kit.cleanup);
    const host=await startHost({...kit.options,extraArgs:['--web-dist',web]});
    cleanup.add(()=>host.stop());
    await kit.install(host,['llm-router']);
    for (const [id,key] of [['agent-runtime','conversation'],['bot','inbox']]) {
      const task=await installLocalPluginAndWait(host,switchKey(kit,id,key),{acceptRisk:false});
      assert.equal(task.status,'done',task.error);
    }
    const session='selected-conversation';
    await host.createSession({session_id:session,title:session});
    const browser=await chromium.launch({headless:true,...(process.env.CHROME_BIN ?
      {executablePath:process.env.CHROME_BIN} : {channel:'chrome'})});
    cleanup.add(()=>browser.close());
    const page=await browser.newPage({viewport:{width:1540,height:1000},locale:'en-US'});
    page.setDefaultTimeout(25000);
    const origin=new URL(host.url).origin;
    const sockets=[];
    page.on('websocket',ws=>sockets.push(new URL(ws.url()).pathname));
    await page.route('**/*',route=>{
      const req=route.request();
      if (new URL(req.url()).origin!==origin) return route.abort();
      return route.continue({headers:{...req.headers(),...host.authHeaders()}});
    });
    await page.goto(host.url+'/#/chat/'+session);
    const active=chat(page).locator('[data-session-id="'+session+'"]').first();
    await active.waitFor();
    await assertGuestBoundary(active);
    await waitUntil(()=>sockets.includes('/api/v1/ws'),{label:'selected Agent chat transport'});
    const {header,app}=botSurfaces(page);
    await clickGuestControl(header);
    await app.waitFor();
    await assertGuestBoundary(app);
  });
