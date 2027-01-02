// Keep the MCP publisher fixed and actually replace each signed stdio program.
// Run only controlled loopback and recording peers in an isolated profile.
import assert from 'node:assert/strict';
import {existsSync, realpathSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import test from 'node:test';
import {randomSecret, waitUntil} from './lib/env.mjs';
import {startHost} from './lib/host_process.mjs';
import {startMockBrowserBridgeServer} from './lib/mcp_stdio.mjs';
import {startMockLlm} from './lib/mock_llm.mjs';
import {processFixtures} from './lib/process_fixtures.mjs';
import {legacyProgramManifest,packageProgram} from './lib/program_package.mjs';
import {approveFixtureTools, extractToolResultText, findToolResults, installLocalPluginAndWait} from './lib/scenario_helpers.mjs';
import {release} from './lib/stream_upgrade.mjs';
import {recordingDesktop} from './lib/recording_desktop.mjs';
import {signedPackages} from './lib/signed_packages.mjs';

const api='/api/v1/p/agistack.';
const plugins='/api/v1/plugins/agistack.';
const session=id=>api+'agent-runtime/sessions/'+id;
const tabs=title=>[{tabId:7, windowId:1, title, url:'http://127.0.0.1/', active:true}];
const listTabs=['browser__browser_list_tabs',{backend:'chrome'}];
const definition=['lsp__lsp',{operation:'goToDefinition',file_path:'main.c',line:1,character:1}];
function reaped(pid) {
  try { process.kill(pid,0); return false; }
  catch(error) { if(error.code==='ESRCH') return true; throw error; }
}

test('desktop Browser crosses v2 to v3, upgrades and rolls back without losing its fixed loopback target',
  {timeout:300000},async t=>{
    const kit=signedPackages();
    const bridge=await startMockBrowserBridgeServer();
    let host;
    t.after(async()=>{await host?.stop(); await bridge.close(); kit.cleanup();});
    const {dataDir,env}=kit.options;
    env.AGISTACK_BROWSER_BRIDGE_TOKEN=undefined;
    env.AGISTACK_BROWSER_BRIDGE_URL=bridge.wsUrl;
    kit.trust(dataDir,'desktop');
    writeFileSync(join(dataDir,'profiles/desktop/profile.patch.yaml'),JSON.stringify({
      version:2,revision:0,rows:{'agistack.browser':{config:{bridge_url:bridge.wsUrl}}},
    }));
    const old=packageProgram(kit,'browser','0.9.0',null,legacyProgramManifest);
    const first=packageProgram(kit,'browser','1.0.0',null);
    const next=packageProgram(kit,'browser','1.1.0',null);
    assert.throws(()=>packageProgram(kit,'browser','1.2.0',null,text=>text.replace(
      'transport = "stdio"', 'transport = "stdio"\nargs = ["--bridge-url","ws://outside.invalid"]'
    )),/manifest schema mismatch at \/runtime\/mcp_servers\/0|invalid desktop stdio profile/);
    host=await startHost({...kit.options,skipDefaultPlugins:true});
    const pid=host.child.pid;
    await kit.install(host,['mcp']);
    const control=plugins+'browser';
    const status=async()=> (await host.json('GET',api+'browser/status')).servers[0];
    async function check() {
      const row=await status();
      assert.equal(row.connected,true,JSON.stringify(row));
      assert.match(row.program_sha256,/^[0-9a-f]{64}$/);
      assert.equal(host.child.pid,pid);
    }
    for (const archive of [old,first,next]) {
      const task=await installLocalPluginAndWait(host,archive,{acceptRisk:false});
      assert.equal(task.status,'done',task.error);
      assert.equal(task.needs_restart,false);
      await check();
    }
    const release=await host.json('GET',control+'/release');
    const job=await host.json('POST',control+'/rollback/'+release.revision);
    const task=await host.pollPluginTask(job.id,{timeoutMs:90000});
    assert.equal(task.status,'done',task.error);
    await check();
    assert.ok(bridge.upgrades.length>=4);
    assert.ok(bridge.upgrades.every(event=>!event.headers.authorization));
    await host.json('PUT',control+'/config',{json:{config:{bridge_url:'ws://outside.invalid:1234/ws',sidecar_bin:''}}});
    await waitUntil(async()=>!(await status()).connected,{label:'reject non-loopback bridge'});
    assert.equal((await status()).error,'connection_failed');
  });

test('signed Browser and LSP keep active calls on their original process and target',
  {timeout:600000,skip:process.platform==='win32'},async t=>{
    const kit=signedPackages();
    const mock=await startMockLlm();
    mock.setDefaultTurn({text:'done'});
    const target=processFixtures(kit);
    const mark=name=>writeFileSync(target.marker(name),'');
    const expectedToken=randomSecret(16);
    const browserGate=Promise.withResolvers();
    let entered=false;
    const first=await startMockBrowserBridgeServer({expectedToken,tabs:async()=>{
      entered=true;
      await browserGate.promise;
      return tabs('private-v1');
    }});
    const second=await startMockBrowserBridgeServer({tabs:tabs('isolated-v2')});
    let host;
    t.after(async()=>{
      browserGate.resolve();
      mark('lsp-one-resume');
      await host?.stop();
      await Promise.all([mock.close(),first.close(),second.close()]);
      kit.cleanup();
    });
    const {env,dataDir}=kit.options;
    env.AGISTACK_BROWSER_BRIDGE_TOKEN=expectedToken;
    env.AGISTACK_BROWSER_BRIDGE_URL=first.wsUrl;
    kit.trust(dataDir,'desktop');
    writeFileSync(join(dataDir,'profiles/desktop/profile.patch.yaml'),JSON.stringify({
      version:2,revision:0,rows:{'agistack.browser':{config:{bridge_url:first.wsUrl}}},
    }));
    host=await startHost(kit.options);
    const original=host.child.pid;
    const get=path=>host.json('GET',path);
    const post=(path,json)=>host.json('POST',path,{json});
    const wait=(condition,label)=>waitUntil(condition,{label,timeoutMs:15000});
    const status=async id=>(await get(api+id+'/status')).servers[0];
    async function check(id,sha) {
      const server=await status(id);
      assert.equal(server.connected,true,id+' '+server.error);
      assert.equal(server.program_sha256,sha);
      assert.equal(host.child.pid,original);
    }
    async function install(id,pack,v2=false) {
      const task=await installLocalPluginAndWait(host,v2?pack.after:pack.before,{acceptRisk:false});
      assert.equal(task.status,'done',id+' '+task.error);
      assert.equal(task.needs_restart,false);
      if(v2 && !pack.native) assert.ok(target.history().some(line=>line.startsWith('exec-'+id+'-')));
      await check(id,v2?pack.current:pack.previous);
    }
    async function rollback(id,pack) {
      const release=await get(plugins+id+'/release');
      const job=await post(plugins+id+'/rollback/'+release.revision);
      const task=await host.pollPluginTask(job.id,{timeoutMs:90000});
      assert.equal(task.status,'done',id+' '+task.error);
      assert.equal(task.needs_restart,false);
      await check(id,pack.previous);
      // The launcher variant additionally records every PID for reap checks.
      if(pack.native) return;
      const children=target.history().filter(line=>line.startsWith('exec-'+id+'-'))
        .map(line=>Number(line.split('-').at(-1)));
      assert.ok(children.length>0 && children.every(pid=>pid>0));
      await wait(()=>children.every(reaped),id+' replaced processes exited');
    }
    async function configure(id,config) {
      await host.json('PUT',plugins+id+'/config',{json:{config}});
      await post(plugins+id+'/toggle',{enabled:false,cascade:false});
      await post(plugins+id+'/toggle',{enabled:true,cascade:false});
    }
    async function turn(id,[suffix,args],expectError=false) {
      await host.createSession({session_id:id,title:id});
      mock.enqueueTurn({toolCalls:[{id,name:'mcp__agistack_'+suffix,arguments:args}]});
      const result=await host.request('POST',session(id)+'/messages',{json:{message:'Check '+id},timeoutMs:90000});
      assert.equal(result.status,200,id);
      const calls=findToolResults(await get(session(id)+'/events'),id);
      assert.equal(calls.length,1,id);
      const text=extractToolResultText(calls[0]);
      assert.equal(calls[0].is_error,expectError,id+' '+text.slice(0,256));
      return text;
    }
    async function pause(id,tool,ready=()=>existsSync(target.marker(id+'-ready'))) {
      mark(id+'-pause');
      const result=turn(id,tool);
      let done=false;
      const readyOrDone=wait(()=>done||ready(),id+' reached original peer');
      await Promise.race([readyOrDone,result.then(()=>assert.fail(id+' was not held by the peer'))])
        .finally(()=>{done=true;});
      return {async finish() {
        mark(id+'-resume');
        return result;
      }};
    }
    await kit.install(host,['mcp','llm-router','agent-runtime']);
    await host.configureMockLlm(mock);

    const browser=target.browser(second);
    await install('browser',browser);
    const prior=await pause('browser-one',listTabs,()=>entered);
    await install('browser',browser,true);
    assert.equal(second.upgrades.length,1);
    assert.ok(!second.upgrades[0].headers.authorization);
    assert.match(await turn('browser-two',listTabs),/isolated-v2/);
    browserGate.resolve();
    assert.match(await prior.finish(),/private-v1/);
    await rollback('browser',browser);
    assert.match(await turn('browser-restored',listTabs),/private-v1/);
    // Same bytes, different URL. A credential must be bound to both.
    await configure('browser',{bridge_url:second.wsUrl,sidecar_bin:''});
    await check('browser',browser.previous);
    assert.match(await turn('browser-moved',listTabs),/isolated-v2/);
    assert.ok(second.upgrades.length>=2);
    assert.ok(second.upgrades.every(event=>!event.headers.authorization));

    const lsp=target.lsp();
    const missing=await installLocalPluginAndWait(host,lsp.before,{acceptRisk:false});
    assert.equal(missing.status,'done',missing.error);
    assert.equal((await status('lsp')).error,'workspace_unavailable');
    await kit.install(host,['dev-workspace']);
    await wait(async()=>(await status('lsp')).connected,'LSP workspace activation');
    await check('lsp',lsp.previous);
    const workspace=api+'dev-workspace/workspace';
    const current=await get(workspace);
    const initial=await pause('lsp-one',definition);
    await install('lsp',lsp,true);
    const selected=await post(workspace+'/switch',{revision:current.revision,path:target.second});
    assert.equal(selected.current_root,realpathSync(target.second));
    await wait(async()=>(await status('lsp')).workspace_revision===selected.revision,'LSP rebind');
    await check('lsp',lsp.current);
    const fresh=await turn('lsp-two',definition);
    assert.match(fresh,/second\/main.c/);
    assert.match(fresh,/beta-root/);
    assert.match(fresh,/two/);
    const old=await initial.finish();
    assert.match(old,/workspace\/main.c/);
    assert.match(old,/alpha-root/);
    assert.match(old,/one/);
    await rollback('lsp',lsp);
    const restored=await turn('lsp-restored',definition);
    assert.match(restored,/second\/main.c/);
    assert.match(restored,/beta-root/);
    assert.match(restored,/\bone\b/);
    assert.doesNotMatch(restored,/\btwo\b/);
    writeFileSync(join(target.second,'main.c'),'malformed');
    const malformed = await turn('malformed',definition,true);
    assert.match(malformed,/protocol error/i);
    assert.doesNotMatch(malformed,/response missing result|wasm guest event failed/i);
    await configure('lsp',{command:target.marker('no-language-server')});
    assert.equal((await status('lsp')).error,'no_tools');
  });

// Exercise both policy-only updates and distinct verified helper bytes.
for (const replace of [false,true]) test('signed CUA versions ' +
  (replace ? 'replace the idle helper and roll back' : 'share a helper while policies drain'),
  {timeout:420000},async t=>{
    const kit=signedPackages();
    const desktop=recordingDesktop(kit);
    const mock=await startMockLlm();
    mock.setDefaultTurn({text:'done'});
    let host;
    t.after(async()=>{
      desktop.resume();
      await host?.stop();
      await mock.close();
      kit.cleanup();
    });
    const [one,two]=release(kit,'cua',[
      ['backend/src/policy.rs','const ORDER: &str = "id";','const ORDER: &str = "displayName";'],
    ],false,{desktopHelper:replace ? desktop.helper : undefined});
    if (replace) {
      writeFileSync(join(kit.stage,'authorized'),'');
      writeFileSync(join(kit.stage,'drag'),'');
    }
    delete kit.options.env.AGISTACK_CUA_HELPER_BIN;
    host=await startHost(kit.options);
    await kit.install(host,['llm-router','agent-runtime']);
    const pid=host.child.pid;
    assert.ok((await host.configureMockLlm(mock)).ok);
    const get=path=>host.json('GET',path);
    const post=(path,json)=>host.json('POST',path,{json});
    const access=api+'cua/access/';
    const install=async pkg=>{
      const task=await installLocalPluginAndWait(host,pkg,{acceptRisk:false});
      assert.equal(task.status,'done',task.error);
      assert.equal(task.needs_restart,false);
    };
    async function list(id,ptc=false) {
      await host.createSession({session_id:id,title:id});
      const hold=replace && id==='cua-old';
      const gesture=hold ? `const app = await cua.getApp("com.demo.Alpha");
        const [win] = await app.getWindows();
        await win.toggleMouse("left","down");
        await win.mouseMove([10,12]);` : '';
      const tool=ptc||hold ? {name:'cua_run_code',arguments:{code:gesture+'return await cua.listApps()'}}:
        {name:'cua',arguments:{method:'listApps',params:{}}};
      mock.enqueueTurn({toolCalls:[{id,...tool}]});
      await Promise.all([
        host.json('POST',session(id)+'/messages',{json:{message:'List the fixture apps'},timeoutMs:90000}),
        approveFixtureTools(host,id,[[id,tool.name]]),
      ]);
      const calls=findToolResults(await get(session(id)+'/events'),id);
      assert.equal(calls.length,1,id);
      const text=extractToolResultText(calls[0]);
      assert.equal(calls[0].is_error,false,text.slice(0,200));
      return text;
    }
    const before=/com\.demo\.Alpha[\s\S]*com\.demo\.Zeta/;
    const after=/com\.demo\.Zeta[\s\S]*com\.demo\.Alpha/;
    await install(one);
    const installedVersion = async () => (await get('/api/v1/plugins')).plugins.find(p=>p.id==='agistack.cua')?.version;
    const initial = await installedVersion();
    assert.ok(initial);
    if (replace) await post(access+'decision',{id:'com.demo.Alpha',decision:'always_allow'});
    const old=list('cua-old');
    let completed=false;
    old.then(()=>{completed=true;},()=>{completed=true;});
    await Promise.race([
      waitUntil(desktop.ready,{timeoutMs:15000,label:'first recording helper request'}),
      old.then(()=>assert.fail('old listing finished early')),
    ]);
    const updating = install(two);
    if (replace) {
      await waitUntil(async () => {
        const version = await installedVersion();
        return version && version !== initial;
      },
        {timeoutMs:15000,label:'new signed CUA policy published'});
      assert.equal(completed,false);
      assert.equal(desktop.pids().length,1);
      assert.deepEqual(desktop.actions(),['down','drag']);
      desktop.resume();
      assert.match(await old,before);
      await updating;
      await waitUntil(() => desktop.pids().length === 2 && reaped(desktop.pids()[0]),
        {label:'old CUA helper retired'});
      assert.match(await list('cua-current'),after);
      assert.deepEqual(desktop.actions(),['down','drag','released','next']);
    } else {
      await updating;
      assert.match(await list('cua-current'),after);
      assert.equal(completed,false);
      desktop.resume();
      assert.match(await old,before);
    }
    assert.match(await list('cua-nested',true),after);
    const id='com.demo.Alpha';
    await post(access+'decision',{id,decision:'always_deny'});
    const info=await get(plugins+'cua/release');
    const job=await post(plugins+'cua/rollback/'+info.revision);
    const task=await host.pollPluginTask(job.id,{timeoutMs:60000});
    assert.equal(task.status,'done',task.error);
    assert.equal(task.needs_restart,false);
    assert.equal((await get(access+'applications')).refusals[0].id,id);
    assert.match(await list('cua-restored'),before);
    assert.equal(host.child.pid,pid);
    const children=desktop.pids();
    assert.equal(children.length,replace ? 3 : 1);
    assert.ok(children.slice(0,-1).every(reaped));
    await post(plugins+'cua/toggle',{enabled:false,cascade:false});
    await waitUntil(()=>children.every(reaped),{label:'last CUA release retired the helper'});
  });

test('signed desktop permission pause survives a helper upgrade and Host restart',
  {timeout: 420000}, async t => {
    const kit = signedPackages();
    const desktop = recordingDesktop(kit);
    const mock = await startMockLlm();
    mock.setDefaultTurn({text:'done'});
    let host;
    t.after(async () => {
      await host?.stop();
      await mock.close();
      kit.cleanup();
    });
    const [one,two] = release(kit,'cua',[],false,{desktopHelper:desktop.helper});
    delete kit.options.env.AGISTACK_CUA_HELPER_BIN;
    const sid = 'permission-wait';
    const op = api+'agent-runtime/operations/permission-pending';
    const receipt = () => host.json('GET',op,{query:{session_id:sid}});
    const install = async file => {
      const task = await installLocalPluginAndWait(host,file,{acceptRisk:false});
      assert.equal(task.status,'done',task.error);
    };
    const call = (id,code) => mock.enqueueTurn({toolCalls:[{
      id,name:'cua_run_code',arguments:{code},
    }]});
    host = await startHost(kit.options);
    await kit.install(host,['llm-router','agent-runtime']);
    assert.ok((await host.configureMockLlm(mock)).ok);
    await install(one);
    // Authorize control once in the conversation, before any system permission.
    const consentSid = 'application-consent';
    const consentOp = api+'agent-runtime/operations/application-pending';
    await host.createSession({session_id:consentSid,title:consentSid});
    call('select', 'return (await cua.getApp("com.demo.Alpha", {access:"control"})).appId');
    await Promise.all([
      host.request('POST',session(consentSid)+'/messages',{json:{message:'Prepare the app',operation_id:'application-pending'},timeoutMs:60000}),
      approveFixtureTools(host,consentSid,[['select','cua_run_code']]),
    ]);
    const readConsent = () => host.json('GET',consentOp,{query:{session_id:consentSid}});
    const pending = await readConsent();
    assert.equal(pending.desktop_review?.state,'request',JSON.stringify(pending));
    assert.equal(pending.desktop_review.access,'control');
    assert.equal(pending.desktop_review.application_id,'com.demo.Alpha');
    const decision = {session_id:consentSid,request_id:'authorize',action:'allow',
      expected_revision:pending.revision,permission_revision:pending.desktop_review.revision};
    const review = json => host.request('POST',consentOp+'/review?action=desktop',{json});
    assert.notEqual((await review({...decision,application_id:'com.demo.Zeta'})).status,200);
    if (process.env.AGISTACK_CUA_ELECTRON_RESTART === '1') {
      await host.stop({keepDirs:true});
      const {reviewApplication} = await import('./cua/review_permissions.mjs');
      await reviewApplication(kit,consentSid,consentOp);
      host = await startHost(kit.options);
      assert.ok((await host.configureMockLlm(mock)).ok);
    } else {
      assert.equal((await review(decision)).status,200);
    }
    await waitUntil(async () => {
      const parent=await readConsent();
      if (!parent.successor_id) return false;
      return (await host.json('GET',api+'agent-runtime/operations/'+parent.successor_id,
        {query:{session_id:consentSid}})).status==='completed';
    },{label:'inline authorization resumed the original task'});
    const grant=await host.json('GET',api+'cua/access/applications');
    assert.equal(grant.grants[0].decision,'always_allow');
    assert.deepEqual(desktop.actions(),[]);
    await host.createSession({session_id:sid,title:sid});
    const windows = 'const app = await cua.getApp("com.demo.Alpha"); return await app.getWindows()';
    call('before','await cua.listApps(); '+windows);
    await Promise.all([
      host.request('POST',session(sid)+'/messages',{json:{message:'Select the window',operation_id:'permission-pending'},timeoutMs:60000}),
      approveFixtureTools(host,sid,[['before','cua_run_code']]),
    ]);
    const paused = await receipt();
    assert.equal(paused.failure?.code,'CUA_ACCESSIBILITY_REQUIRED', JSON.stringify(paused));
    assert.deepEqual(desktop.actions(),['A']);
    await install(two);
    const pid = host.child.pid;
    await host.stop({keepDirs:true});
    if (process.env.AGISTACK_CUA_ELECTRON_RESTART === '1') {
      const {reviewPermissions} = await import('./cua/review_permissions.mjs');
      await reviewPermissions(kit,sid);
      assert.deepEqual(desktop.actions(),['A']);
    }
    host = await startHost(kit.options);
    assert.notEqual(host.child.pid,pid);
    assert.ok((await host.configureMockLlm(mock)).ok);
    assert.equal((await receipt()).failure.actions.includes('resume'),false);
    // Both sessions are blocked on the same permission. Only the one which
    // explicitly opened the OS flow can resume on the late native signal.
    if (process.platform==='darwin') {
      const autoSid = 'permission-auto';
      const autoOp = api+'agent-runtime/operations/permission-auto';
      const readAuto = () => host.json('GET',autoOp,{query:{session_id:autoSid}});
      await host.createSession({session_id:autoSid,title:autoSid});
      call('await-os',windows);
      await Promise.all([
        host.request('POST',session(autoSid)+'/messages',{json:{message:'Check this window',operation_id:autoSid},timeoutMs:60000}),
        approveFixtureTools(host,autoSid,[['await-os','cua_run_code']]),
      ]);
      const wait = await readAuto();
      assert.equal(wait.desktop_review?.state,'system',JSON.stringify(wait));
      const auto = await host.json('POST',autoOp+'/review?action=desktop',{json:{
        session_id:autoSid,request_id:'open-accessibility',expected_revision:wait.revision,
        permission_revision:wait.desktop_review.revision,action:'request_system',
      }});
      assert.equal(auto.desktop_review.state,'waiting');
      assert.ok(existsSync(join(kit.stage,'requested')));
      assert.equal((await receipt()).successor_id,undefined);
      writeFileSync(join(kit.stage,'authorized'),'');
      await waitUntil(async () => {
        const next = (await readAuto()).successor_id;
        return next && (await host.json('GET',api+'agent-runtime/operations/'+next,
          {query:{session_id:autoSid}})).status==='completed';
      },{label:'only the requesting session continues'});
      assert.equal((await receipt()).successor_id,undefined);
    }
    writeFileSync(join(kit.stage,'authorized'),'');
    const ready = await receipt();
    assert.ok(ready.failure.actions.includes('resume'));
    assert.deepEqual(desktop.actions(),['A']);
    const confirm = () => host.request('POST',op+'/review?action=resume',{json:{
      session_id:sid,request_id:'resume-permission',expected_revision:ready.revision,
    },timeoutMs:60000});
    const replaced = join(kit.stage,'changed');
    // A recycled PID or missing start time cannot identify the original app.
    for (const change of ['pid','start','missing']) {
      writeFileSync(replaced,change);
      assert.equal((await confirm()).status,409,change);
      assert.deepEqual(desktop.actions(),['A']);
    }
    writeFileSync(replaced,'');
    call('after',windows);
    await Promise.all([
      confirm().then(response=>assert.equal(response.status,200)),
      approveFixtureTools(host,sid,[['after','cua_run_code']]),
    ]);
    const parent = await receipt();
    assert.ok(parent.successor_id);
    assert.equal(parent.failure.actions.includes('resume'),false);
    const child = api+'agent-runtime/operations/'+parent.successor_id;
    await waitUntil(async () => (await host.json('GET',child,{query:{session_id:sid}})).status==='completed',
      {label:'resumed operation'});
    await confirm();
    assert.deepEqual(desktop.actions(),['A','B']);
  });
