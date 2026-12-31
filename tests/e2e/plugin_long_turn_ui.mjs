// Real signed plugins and host, with a deterministic provider on a private loopback port.
import { chat, sessionList } from './lib/plugin_frames.mjs';
import assert from 'node:assert/strict';
import {existsSync,readFileSync,writeFileSync} from 'node:fs';
import {createRequire} from 'node:module';
import {join} from 'node:path';
import test from 'node:test';
import {REPO_ROOT,assertBinaryExists,randomSecret,waitUntil} from './lib/env.mjs';
import {startHost} from './lib/host_process.mjs';
import {startMockLlm} from './lib/mock_llm.mjs';
import {findEventsByType,findToolResults,getEventData,startCloudWithSuperadmin} from './lib/scenario_helpers.mjs';
import {allowLoopbackNetworkPolicy,scriptMaxTokensSse} from './lib/phase_mocks.mjs';
import {packageVersion,signedPackages} from './lib/signed_packages.mjs';

const {chromium,_electron}=createRequire(join(REPO_ROOT,'apps/web/package.json'))('playwright-core');
const desktop=join(REPO_ROOT,'apps/desktop');
const web=process.env.AGISTACK_WEB_DIST ?? join(REPO_ROOT,'apps/web/dist');
const agent='agistack.agent-runtime';
const root='/api/v1/p/'+agent;
const session='long-running-turn';
const fullAccess='full-access-turn';
const prompt='Inspect the workspace and keep the original task in context.';
const bash=(id,command)=>({id,name:'bash',arguments:{command}});
const eventsOf=(events,type)=>findEventsByType(events,type).map(getEventData);
const audit=(events,type)=>eventsOf(events,'plugin_custom')
  .filter(p=>p.plugin_id===agent && p.event_type===type).map(p=>p.payload);

async function seed(host,kit,mock,auth) {
  await kit.install(host,['llm-router','agent-runtime','tools-workspace'],auth);
  if (host.profile === 'cloud') await allowLoopbackNetworkPolicy(host, auth);
  await host.configureMockLlm(mock,{auth});
  await host.json('PUT',root+'/permissions',{auth,json:{preset:'workspace_write'}});
  for (let n=1;n<=7;n++) writeFileSync(join(host.workspaceDir,'note-'+n),'note '+n);
  for (const id of [session, fullAccess]) await host.createSession({session_id:id,title:id},auth);
}

function scenario(mock,cloud) {
  const steps=[];
  mock.setDefaultTurn(({body})=>{
    steps.push(body);
    const n=steps.length;
    if (n<=7) return {toolCalls:[{id:'read-'+n,name:'read',arguments:{path:'note-'+n}}]};
    if (n===8) return {toolCalls:[bash('fresh-write','printf once >> approved-marker')]};
    // Cloud requires Docker for shell commands. Exercise a real denial there
    // and perform a single permitted, independently observable file write.
    if (cloud && n===9) return {toolCalls:[{id:'allowed-write',name:'write',
      arguments:{path:'permitted-marker',content:'once'}}]};
    return {text:'Final marker recorded.'};
  });
  return steps;
}

async function open(page,id) {
  await page.getByTestId('nav-view-'+agent+':chat').click();
  await sessionList(page).getByTestId('session-item-'+id).locator('.session-item-hit').click();
  await chat(page).locator('[data-session-id="'+id+'"]').waitFor();
}

async function run(page,mock,get,workspace,kit,t,cloud=false) {
  const {plugins}=await get('/api/v1/plugins');
  for (const name of ['llm-router','agent-runtime','tools-workspace']) {
    const id='agistack.'+name;
    const active=plugins.find(entry=>entry.id===id);
    assert.equal(active?.state,'active',id);
    assert.equal(active.version,packageVersion(kit.pack(name)),id);
    t.diagnostic(id+'@'+active.version);
  }
  assert.equal((await get(root+'/permissions')).preset,'workspace_write');
  const steps=scenario(mock,cloud);
  const events=()=>get(root+'/sessions/'+session+'/events');
  await open(page,session);
  await chat(page).locator('.composer-textarea').fill(prompt);
  await chat(page).locator('.composer-send-btn').click();
  const approval=chat(page).getByTestId('approval-card-fresh-write');
  await approval.waitFor();
  const waiting=sessionList(page).getByTestId('session-item-'+session)
    .locator('[data-session-status="awaiting_approval"]');
  await waiting.waitFor();
  assert.equal(steps.length,8);
  assert.ok(JSON.stringify(steps[7].messages).includes(prompt));
  const before=await events();
  // The dispatch journal records intent before the permission middleware.
  assert.equal(audit(before,'tool.dispatch.v1').filter(x=>x.call_id==='fresh-write').length,1);
  assert.equal(findToolResults(before,'fresh-write').length,0);
  for (let n=1;n<=7;n++) assert.equal(findToolResults(before,'read-'+n)[0].is_error,false);
  assert.equal(await chat(page).getByTestId('supervision-panel').count(),0);
  assert.equal(existsSync(join(workspace,'approved-marker')),false);
  await approval.getByRole('button',{name:cloud ? /Deny|拒绝/ : /Approve Once|本次允许/}).click();
  await chat(page).getByText('Final marker recorded.',{exact:false}).first().waitFor();
  await waitUntil(async()=>eventsOf(await events(),'turn_end').at(-1)?.reason==='completed',
    {label:'approval continuation completed'});
  await waiting.waitFor({state:'hidden'});
  const after=await events();
  assert.equal(steps.length,cloud ? 10 : 9);
  assert.equal(steps.some(body=>body.tools?.some(tool=>tool.function?.name==='submit_supervisor_verdict')),false);
  assert.equal(eventsOf(after,'plugin_custom').some(e=>e.event_type.startsWith('supervisor.')),false);
  if (cloud) {
    assert.equal(existsSync(join(workspace,'approved-marker')),false);
    assert.equal(findToolResults(after,'fresh-write')[0].is_error,true);
    assert.equal(audit(after,'tool.dispatch.v1').filter(x=>x.call_id==='allowed-write').length,1);
    const [write]=findToolResults(after,'allowed-write');
    assert.equal(write.is_error,false);
    assert.equal(readFileSync(join(workspace,'permitted-marker'),'utf8'),'once');
  } else {
    assert.equal(audit(after,'tool.dispatch.v1').filter(x=>x.call_id==='fresh-write').length,1);
    assert.equal(readFileSync(join(workspace,'approved-marker'),'utf8'),'once');
  }
}

test('Chrome reaches the eighth tool directly and still enforces approval',{timeout:600000},async t=>{
  const kit=signedPackages();
  const mock=await startMockLlm();
  const {host,adminAuth,adminEmail,adminPassword}=await startCloudWithSuperadmin(t,{
    adminPassword:'Aa!'+randomSecret(),hostOpts:{env:kit.options.env,extraArgs:['--web-dist',web]},
  });
  t.after(kit.cleanup);
  t.after(()=>mock.close());
  await seed(host,kit,mock,adminAuth);
  const browser=await chromium.launch({headless:true,...(process.env.CHROME_BIN
    ? {executablePath:process.env.CHROME_BIN} : {channel:'chrome'})});
  try {
    const page=await browser.newPage({viewport:{width:1440,height:960}});
    await page.goto(host.url);
    // The web shell keeps the authentication token in memory only.
    const login=async()=>{
      await page.getByTestId('host-login-email').fill(adminEmail);
      await page.getByTestId('host-login-password').fill(adminPassword);
      await page.getByTestId('host-login-submit').click();
    };
    await login();
    await run(page,mock,path=>host.json('GET',path,{auth:adminAuth}),host.workspaceDir,kit,t,true);
  } finally {await browser.close();}
});

async function withDesktop(t,exercise) {
  const kit=signedPackages();
  t.after(kit.cleanup);
  const mock=await startMockLlm();
  t.after(()=>mock.close());
  const host=await startHost(kit.options);
  try {await seed(host,kit,mock);}
  finally {await host.stop({keepDirs:true});}
  const {PATH,TMPDIR,LANG,DISPLAY,XAUTHORITY,SystemRoot}=process.env;
  const {workspaceDir,dataDir}=kit.options;
  const app=await _electron.launch({
    executablePath:createRequire(join(desktop,'package.json'))('electron'),
    args:[join(desktop,'dist/main.js'),'--user-data-dir='+join(kit.stage,'profile')],
    cwd:workspaceDir,
    env:{...kit.options.env,PATH,TMPDIR,LANG,DISPLAY,XAUTHORITY,SystemRoot,ZDOTDIR:kit.stage,
      AGISTACK_WORKSPACE:workspaceDir,AGISTACK_ALLOWED_WORKSPACE_ROOTS:workspaceDir,
      AGISTACK_DATA_DIR:dataDir,AGISTACK_HOST_BIN:assertBinaryExists('host'),
      AGISTACK_WEB_DIST:web,AGISTACK_MODELS_DEV_OFFLINE:'1'},
  });
  try {
    const page=await app.firstWindow();
    await chat(page).locator('.composer-textarea').waitFor();
    const get=path=>page.evaluate(async url=>{
      const response=await fetch(url);
      if (!response.ok) throw new Error(url+' '+response.status);
      return response.json();
    },path);
    // Runtime permission overrides do not survive the restart into Electron.
    const setPreset=preset=>page.evaluate(async ({path,preset})=>{
      const response=await fetch(path,{method:'PUT',headers:{'Content-Type':'application/json'},
        body:JSON.stringify({preset})});
      if (!response.ok) throw new Error(path+' '+response.status);
    },{path:root+'/permissions',preset});
    await setPreset('workspace_write');
    await exercise({page,mock,get,workspaceDir,kit,setPreset});
  } finally {await app.close();}
}

test('Electron reaches the eighth tool directly and still enforces approval',{timeout:600000},async t=>{
  await withDesktop(t,async({page,mock,get,workspaceDir,kit,setPreset})=>{
    await run(page,mock,get,workspaceDir,kit,t);

    await t.test('Full access runs bash on step eight without a review or approval',async()=>{
      await setPreset('full_access');
      assert.equal((await get(root+'/permissions')).preset,'full_access');
      let calls=0;
      mock.setDefaultTurn(()=>{
        const n=++calls;
        if (n<=7) return {toolCalls:[{id:'read-'+n,name:'read',arguments:{path:'note-'+n}}]};
        if (n===8) return {toolCalls:[bash('full-bash','cd . && printf once >> full-marker')]};
        return {text:'Full access task completed.'};
      });
      await open(page,fullAccess);
      await chat(page).locator('.composer-textarea').fill(prompt);
      await chat(page).locator('.composer-send-btn').click();
      await chat(page).getByText('Full access task completed.',{exact:false}).first().waitFor();
      const events=await get(root+'/sessions/'+fullAccess+'/events');
      assert.equal(calls,9);
      assert.equal(eventsOf(events,'turn_end').at(-1)?.reason,'completed');
      assert.equal(eventsOf(events,'plugin_custom').some(e=>e.event_type.startsWith('supervisor.')),false);
      assert.equal(findToolResults(events,'full-bash')[0].is_error,false);
      assert.equal(readFileSync(join(workspaceDir,'full-marker'),'utf8'),'once');
      assert.deepEqual(await get(root+'/sessions/'+fullAccess+'/approvals'),[]);
    });
  });
});

test('Electron recovers bounded writes and resumes partial and empty output limits',{timeout:600000},async t=>{
  await withDesktop(t,async({page,mock,get,workspaceDir})=>{
    const events=()=>get(root+'/sessions/'+session+'/events');
    await open(page,session);
    const send=async text=>{
      await chat(page).locator('.composer-textarea').fill(text);
      await chat(page).locator('.composer-send-btn').click();
    };
    mock.clearRequests();
    mock.enqueueScript(scriptMaxTokensSse({text:'Working',truncatedToolCall:{
      id:'cut',name:'write',partialJson:'{"path":"cut.txt","content":"unsafe',
    }}));
    mock.enqueueTurn({toolCalls:[{id:'small',name:'write',arguments:{path:'part.txt',content:'fixture'}}]});
    mock.enqueueTurn({toolCalls:[{id:'verify',name:'read',arguments:{path:'part.txt'}}]});
    mock.enqueueScript(({body})=>{
      const report=body.tools.find(tool=>tool.function?.name==='report_delivery');
      const evidence=report?.function.parameters.properties.evidence.items.enum;
      if (!evidence) return {text:'Missing reference list'};
      return {toolCalls:[{id:'delivery',name:'report_delivery',arguments:{outcome:'delivered',evidence,remaining:''}}]};
    });
    mock.enqueueTurn({text:'Verified the small file.'});
    await send('Write and check the small fixture file.');
    await waitUntil(async()=>eventsOf(await events(),'turn_end').length===1,{label:'bounded recovery settled'});
    const after=await events();
    assert.equal(existsSync(join(workspaceDir,'cut.txt')),false);
    assert.equal(readFileSync(join(workspaceDir,'part.txt'),'utf8'),'fixture');
    assert.equal(findToolResults(after,'cut').length,0);
    assert.equal(findToolResults(after,'small').length,1);
    assert.equal(findToolResults(after,'verify')[0].is_error,false);
    assert.equal(audit(after,'model.retry.v1')[0].strategy,'single_bounded_action');
    assert.equal(audit(after,'model.truncation.v1')[0].usage.completion_tokens,64);
    assert.equal(audit(after,'delivery.v1')[0].delivery.outcome,'delivered');
    await chat(page).getByTestId('turn-delivery-1').waitFor();
    const messages=mock.requests.filter(r=>r.body?.messages);
    assert.equal(messages.length,5);
    assert.match(JSON.stringify(messages[1].body.messages),/Recovery after OUTPUT_LIMIT/);
    assert.doesNotMatch(JSON.stringify(messages[1].body.messages),/cut\.txt/);
    for (const text of ['A bounded fragment','']) {
      mock.clearRequests();
      mock.enqueueScript(scriptMaxTokensSse({text}));
      mock.enqueueTurn({text:'Only the remaining work '+(text?'A':'B')});
      await send('Generate a separate answer with a fixed output limit.');
      const button=chat(page).locator('.turn-resume button').last();
      await button.waitFor();
      assert.equal(eventsOf(await events(),'turn_end').at(-1).reason,text?'max_tokens':'error');
      assert.equal(mock.requests.filter(r=>r.body?.messages).length,1);
      await button.click();
      await chat(page).getByText('Only the remaining work '+(text?'A':'B'),{exact:false}).first().waitFor();
      const attempts=mock.requests.filter(r=>r.body?.messages);
      assert.equal(attempts.length,2);
      assert.match(JSON.stringify(attempts[1].body.messages),/OUTPUT_LIMIT/);
      assert.equal(findToolResults(await events(),'small').length,1);
    }
  });
});
