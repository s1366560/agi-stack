// Exercise both signed publishers against a single running host. Gate actual
// network packets and tool calls so publication cannot race the assertion.
import assert from 'node:assert/strict';
import {spawn,execFileSync} from 'node:child_process';
import {copyFileSync,existsSync,writeFileSync} from 'node:fs';
import {basename,dirname,join} from 'node:path';
import test from 'node:test';
import {DatabaseSync} from 'node:sqlite';
import {waitUntil} from './lib/env.mjs';
import {startHost} from './lib/host_process.mjs';
import {startMockLlm} from './lib/mock_llm.mjs';
import {packTimeout,releaseTimeout,signedPackages} from './lib/signed_packages.mjs';
import {assertResourceGrants,streamPackages} from './lib/stream_upgrade.mjs';
import {connectRawWs} from './lib/ws_client.mjs';
import {findEventsByType,findToolResults,installLocalPluginAndWait,waitForPendingApproval} from './lib/scenario_helpers.mjs';

const agent='agistack.agent-runtime', router='agistack.llm-router';
const api='/api/v1/p/'+agent;
const path=id=>api+'/sessions/'+id;
const release=id=>'/api/v1/plugins/'+id+'/release';
const prompt=id=>'prompt-'+id;
const message=id=>({message:prompt(id),attachment_ids:[]});
const seq=ws=>ws.jsonFrames.filter(f=>f.wire==='session_event').map(f=>f.event.seq);
const delta=(ws,text)=>ws.waitForJson(f=>f.frame?.frame==='text_delta' && f.frame.text===text,10000);
const ended=(ws,reason='completed')=>ws.waitForJson(f=>f.wire==='projection' &&
  f.snapshot.last_turn_end_reason===reason,10000);

test('stream upgrades keep turns pinned across tool execution, approval and rollback',{timeout:releaseTimeout(600000,7)},async t=>{
  const migration = process.env.AGISTACK_MIGRATION_HOST;
  const publisher = process.env.AGISTACK_E2E_PUBLISHER_BIN;
  const kit=signedPackages(publisher ? {
    cli:(...args)=>execFileSync(publisher,args,{stdio:'pipe',timeout:packTimeout(args[0])}),
  } : {});
  const mock=await startMockLlm();
  const sockets=[];
  const gates=[];
  let host;
  t.after(async()=>{
    for(const gate of gates) gate.resolve();
    for(const ws of sockets) await ws.close();
    await host?.stop();
    await mock.close();
    kit.cleanup();
  });
  const {model1,model2,agent1,agent2,oldModel,oldAgent}=await streamPackages(kit,{legacy:true});
  copyFileSync(model1,join(dirname(agent1),basename(model1)));
  const spawnHost=migration ? (spec,{workspaceDir})=>spawn(migration,spec.args,{
    cwd:workspaceDir,env:spec.env,stdio:['ignore','pipe','pipe'],
  }) : undefined;
  host=await startHost({...kit.options,spawnHost,extraArgs:['--local-market-dir',dirname(agent1)]});
  const pid=host.child.pid;
  const get=url=>host.json('GET',url);
  const post=(url,json)=>host.json('POST',url,{json});
  const events=id=>get(path(id)+'/events');
  async function publish(pkg,id) {
    const task=await installLocalPluginAndWait(host,pkg,{acceptRisk:false});
    assert.equal(task.status,'done',id+' '+task.error);
    assert.equal(task.needs_restart,false);
    if(pkg!==oldModel && pkg!==oldAgent) return get(release(id));
  }
  async function rollback(id) {
    const before=await get(release(id));
    const job=await post('/api/v1/plugins/'+id+'/rollback/'+before.revision);
    const task=await host.pollPluginTask(job.id);
    assert.equal(task.status,'done',id+' '+task.error);
    assert.equal(task.needs_restart,false);
  }
  async function open(id,after_seq) {
    if(after_seq===undefined) await host.createSession({session_id:id,title:id});
    const ws=await connectRawWs(host.wsUrl+'/api/v1/ws',{headers:host.authHeaders()});
    sockets.push(ws);
    ws.sendJson({type:'subscribe',session_id:id,after_seq});
    await ws.waitForJson(f=>f.wire==='projection' && f.session_id===id,5000);
    return ws;
  }
  kit.trust(host.dataDir,host.profile);
  await publish(oldModel,router);
  await publish(oldAgent,agent);
  await host.configureMockLlm(mock,{model:'first'});
  const legacy=await pause('legacy');
  check('legacy');
  // An unreviewed replacement must leave the legacy stream and grants intact.
  const denied=await installLocalPluginAndWait(host,agent1,{acceptRisk:false});
  assert.equal(denied.status,'failed');
  assert.equal(denied.error,'parallel release requires additional permissions');
  const index='agistack-local';
  await post('/api/v1/plugins/market/indexes/refresh',{index_id:index});
  const {items}=await get('/api/v1/plugins/market/search?index_id='+index);
  async function migrate(id,grants,whileDraining) {
    const spec=items.find(row=>row.id===id)?.install_spec;
    assert.ok(spec,'expected signed '+id+' in the isolated local market');
    const {update_review:review}=await post('/api/v1/plugins/inspect',{spec});
    assert.equal(review.plugin_id,id);
    assert.deepEqual(review.missing_permissions.toSorted(),grants.toSorted());
    const update=await post('/api/v1/plugins/'+id+'/update',{
      local_spec:spec,approved_review:review,target_version:review.target_version,
      expected_sha256:review.expected_sha256,
    });
    if(whileDraining) await whileDraining(update.id);
    const applied=await host.pollPluginTask(update.id);
    assert.equal(applied.status,'done',applied.error);
    assert.equal(applied.needs_restart,false);
    assert.equal(host.child.pid,pid);
  }
  // A model stream bypasses the router's HTTP handlers. Keep it in flight
  // while the approved update closes router admission. Agent stays available.
  await migrate(router,['event:request:host.model_provider'],async taskId=>{
    const task=()=>get('/api/v1/plugins/tasks/'+taskId);
    const draining=await waitUntil(async()=>{
      const t=await task();
      return t.stage==='draining'||['done','failed','cancelled'].includes(t.status) ? t : null;
    },{label:'router drain',timeoutMs:30000});
    assert.equal(draining.stage,'draining',draining.error);
    const paused=await host.request('GET','/api/v1/p/'+router+'/status');
    assert.equal(paused.status,503,'router should reject new calls during cutover');
    const operation=()=>get(api+'/operations/op-legacy?session_id=legacy');
    assert.equal((await operation()).status,'running');
    assert.equal((await task()).stage,'draining','migration passed a live model stream');
    legacy.finish();
    await delta(legacy.ws,'legacy-b');
    await ended(legacy.ws);
    await waitUntil(async()=> (await operation()).status==='completed',
      {label:'legacy receipt',timeoutMs:5000});
  });
  await migrate(agent,['event:request:host.harness','event:request:cua.permission.check',
    'event:request:cua.permission.review','event:request:opensky.sharing.check']);
  const ports={[agent]:'harness',[router]:'model_provider'};
  await assertResourceGrants(host,ports);
  // Vec<u8> expands each 0xff byte to four bytes in a JSON guest frame.
  // The upload and the response must stay with the authenticated host request.
  const attachment=Buffer.alloc(1200*1024,0xff);
  const meta=await post(path('legacy')+'/attachments',{
    filename:'large.bin',mime_type:'application/octet-stream',data_base64:attachment.toString('base64'),
  });
  assert.equal(meta.byte_size,attachment.length);
  async function checkAttachment(){
    const response=await host.request('GET',api+'/attachments/'+encodeURIComponent(meta.id));
    assert.equal(response.status,200);
    assert.equal(response.headers.get('content-type'),'application/octet-stream');
    assert.equal(response.headers.has('x-agistack-resource-body'),false);
    assert.ok(response.buffer.equals(attachment),'attachment bytes changed across generation');
  }
  await checkAttachment();
  if (migration) {
    const contracts = file=>JSON.parse(execFileSync(file,['export-contracts','--require-plugin-host'])).service_contracts;
    assert.ok(Object.keys(contracts(migration)).length>0);
    assert.deepEqual(contracts(process.env.AGISTACK_HOST_BIN),{});
    const recorded=await events('legacy');
    assert.equal(findEventsByType(recorded,'turn_end').length,1);
    const releases=await Promise.all([get(release(agent)),get(release(router))]);
    for (const ws of sockets.splice(0)) await ws.close();
    await host.stop({keepDirs:true});
    host=await startHost(kit.options);
    assert.notEqual(host.child.pid,pid);
    await assertResourceGrants(host,ports);
    await checkAttachment();
    assert.deepEqual(await events('legacy'),recorded);
    for (const [i,id] of [agent,router].entries()) {
      const after=await get(release(id));
      assert.equal(after.artifact,releases[i].artifact,id);
      assert.equal(after.revision,releases[i].revision,id);
    }
    mock.enqueueTurn({text:'migrated'});
    const resumed=await post(path('legacy')+'/messages',message('resumed'));
    assert.equal(resumed.final_text,'migrated');
    check('resumed');
    console.log('Resumed the drained legacy stream on the adapter-free shipping host');
    return;
  }
  const initial=await get(release(agent));
  assert.deepEqual(initial.unavailable_optional,['capability:dev-workspace','capability:workspace-tools']);
  const noWorkspace=await host.request('POST',api+'/sessions',{json:{
    title:'missing provider',workspace_binding:{
      workspace_id:'missing',revision:1,folders:[{source_root:host.workspaceDir,path:host.workspaceDir}],
    },
  }});
  assert.equal(noWorkspace.status,503);
  await kit.install(host,['tools-workspace']);
  assert.deepEqual((await get(release(agent))).unavailable_optional,['capability:dev-workspace']);
  await host.json('PUT',api+'/permissions',{json:{preset:'workspace_write'}});
  function requests() {return mock.requests.filter(r=>r.body?.messages).map(r=>r.body);}
  function check(id,modelV2=false,agentV2=false,model='first') {
    const body=requests().at(-1);
    assert.equal(body?.model,model,id);
    assert.equal(body.stream,true);
    assert.equal(body.store,modelV2?false:undefined,id);
    const user=JSON.stringify(body.messages.findLast(m=>m.role==='user'));
    assert.ok(user.includes(prompt(id)),id);
    assert.equal(user.includes('[V2] '+prompt(id)),agentV2,id);
  }
  async function pause(id) {
    const ws=await open(id);
    const gate=Promise.withResolvers();
    gates.push(gate);
    mock.enqueueTurn({text:[id+'-a',id+'-b'],beforeChunk:i=>i===1?gate.promise:undefined});
    const command={...message(id),operation_id:'op-'+id};
    ws.sendJson({type:'send_message',session_id:id,...command});
    await delta(ws,id+'-a');
    return {ws,command,finish:gate.resolve};
  }
  async function tool(id,command,timeout_ms) {
    await host.createSession({session_id:id,title:id});
    mock.enqueueTurn({toolCalls:[{id,name:'bash',arguments:{command,timeout_ms}}]});
    const turn=host.request('POST',path(id)+'/messages',{json:message(id),timeoutMs:180000});
    const [pending]=await waitForPendingApproval(host,id);
    assert.equal(pending.call_id,id);
    const approve=()=>post(path(id)+'/approvals/'+id,{decision:'approve_once'});
    return {approve,async verify(){
      const res=await turn;
      assert.equal(res.json?.reason,'completed',id+' '+res.status);
      const rows=await events(id);
      const results=findToolResults(rows,id);
      assert.equal(results.length,1);
      assert.equal(results[0].is_error,false,JSON.stringify(results[0]).slice(0,300));
      // The terminal card also contains the command text, even on failure.
      const output=JSON.parse(results[0].content[0].text);
      assert.equal(output.exit_code,0,id);
      assert.equal(output.stdout.trim(),'gate-open',id);
      assert.equal(findEventsByType(rows,'turn_end').length,1);
    }};
  }
  const old=await pause('old');
  check('old');
  const waiting=await tool('waiting','echo gate-open');
  check('waiting');
  // The bash tool uses /bin/sh, where brace expansion is optional. Only the
  // resume file should open this gate. Allow the sandbox's full two minutes
  // for two cold Wasm compilations and signed promotion under contention.
  const running=await tool('running',
    'touch started || exit 1; while [ ! -f resume ]; do sleep 1 || exit 1; done; echo gate-open',120000);
  await running.approve();
  await waitUntil(()=>existsSync(join(host.workspaceDir,'started')),{label:'tool started',timeoutMs:5000});
  await publish(model2,router);
  const middle=await pause('middle');
  check('middle',true);
  middle.finish();
  await ended(middle.ws);
  await host.configureMockLlm(mock,{model:'second'});
  await publish(agent2,agent);
  await checkAttachment();
  const newer=await pause('new');
  check('new',true,true,'second');
  // Both continuations must use the original transport and original model.
  const early=findToolResults(await events('running'),'running');
  assert.equal(early.length,0,'tool finished before release '+JSON.stringify(early).slice(0,400));
  mock.enqueueTurn({text:'running done'});
  writeFileSync(join(host.workspaceDir,'resume'),'go');
  await running.verify();
  check('running');
  mock.enqueueTurn({text:'waiting done'});
  await waiting.approve();
  await waiting.verify();
  check('waiting');
  const retry=await post(path('old')+'/messages',old.command);
  assert.equal(retry.operation_id,old.command.operation_id);
  assert.equal(retry.status,'running');
  old.finish();
  await delta(old.ws,'old-b');
  await ended(old.ws);
  assert.equal((await post(path('old')+'/messages',old.command)).status,'completed');
  const rows=await events('old');
  assert.equal(findEventsByType(rows,'user_message').length,1);
  assert.equal(findEventsByType(rows,'turn_end').length,1);
  assert.deepEqual(seq(old.ws),rows.map(r=>r.seq));
  const pivot=seq(old.ws).at(-1);
  await old.ws.close();
  sockets.splice(sockets.indexOf(old.ws),1);
  mock.enqueueTurn({text:'continuation'});
  await post(path('old')+'/messages',message('continue'));
  check('continue',true,true,'second');
  const replay=await open('old',pivot);
  const tail=(await events('old')).filter(r=>r.seq>pivot);
  await waitUntil(()=>seq(replay).length>=tail.length,{label:'replay after cutover'});
  assert.deepEqual(seq(replay),tail.map(r=>r.seq));
  const cancelling=await pause('cancel');
  check('cancel',true,true,'second');
  await rollback(agent);
  await checkAttachment();
  const restoredAgent=await pause('agent-restored');
  check('agent-restored',true,false,'second');
  restoredAgent.finish();
  await ended(restoredAgent.ws);
  await rollback(router);
  await assertResourceGrants(host,ports);
  assert.equal((await post(path('cancel')+'/cancel',{})).cancelled,true);
  await ended(cancelling.ws,'aborted');
  newer.finish();
  await delta(newer.ws,'new-b');
  await ended(newer.ws);
  assert.deepEqual(seq(newer.ws),(await events('new')).map(r=>r.seq));
  assert.ok(!cancelling.ws.jsonFrames.some(f=>f.frame?.text==='cancel-b'));
  assert.equal(host.child.pid,pid);
  assert.equal(host.child.exitCode,null);
  for(const ws of sockets) assert.deepEqual(ws.jsonFrames.filter(f=>f.wire==='error')
    .map(f=>[f.session_id,f.operation_id,f.failure?.code]),[]);
  mock.enqueueTurn({text:'rolled back'});
  await post(path('new')+'/messages',message('rolled'));
  check('rolled',false,false,'second');

  // This database belongs only to this disposable profile. Simulate a
  // rejected KV commit and verify both the active and restored handles.
  const db=new DatabaseSync(join(host.dataDir,'agistack.db'));
  try {
    db.exec(`CREATE TRIGGER reject_binding BEFORE INSERT ON runtime_settings
      WHEN NEW.namespace='kv:default:agistack.llm-router:active_binding'
      BEGIN SELECT RAISE(ABORT,'injected failure'); END`);
    const res=await host.request('POST','/api/v1/p/'+router+'/configure',{json:{
      provider_id:'openai_compatible',base_url:mock.openaiBaseUrl,model:'discarded',activate:true,
    }});
    assert.equal(res.status,503);
  } finally {
    db.exec('DROP TRIGGER IF EXISTS reject_binding');
    db.close();
  }
  mock.enqueueTurn({text:'still active'});
  await post(path('new')+'/messages',message('active'));
  check('active',false,false,'second');
  for(const ws of sockets.splice(0)) await ws.close();
  await host.stop();
  host=await startHost(kit.options);
  mock.enqueueTurn({text:'retained'});
  await post(path('new')+'/messages',message('retained'));
  check('retained',false,false,'second');
  const prior=requests().length;
  await post('/api/v1/plugins/'+router+'/toggle',{enabled:false,cascade:false});
  assert.ok((await get(release(agent))).unavailable_optional.includes('capability:llm'));
  const missing=await host.request('POST',path('new')+'/messages',{json:message('absent')});
  assert.equal(missing.status,503);
  assert.match(missing.text,/MODEL_UNAVAILABLE/);
  assert.equal(requests().length,prior);
  assert.ok(!JSON.stringify(await events('new')).includes(prompt('absent')));
});
