// Run with node --test tests/e2e/plugin_bot_acp_upgrade.mjs after building the Host.
import assert from 'node:assert/strict';
import {existsSync, readFileSync} from 'node:fs';
import {dirname,join} from 'node:path';
import {DatabaseSync} from 'node:sqlite';
import test from 'node:test';
import {DEFAULT_TIMEOUT_MS,waitUntil} from './lib/env.mjs';
import {startHost} from './lib/host_process.mjs';
import {startMockLlm} from './lib/mock_llm.mjs';
import {installLocalPluginAndWait} from './lib/scenario_helpers.mjs';
import {signedPackages,releaseTimeout} from './lib/signed_packages.mjs';
import {release} from './lib/stream_upgrade.mjs';

// The same real peer serves both releases. Reuse the RPC id across processes
// to catch decisions routed to the wrong channel.
const peer = String.raw`
const {appendFileSync} = require('node:fs');
const {createInterface} = require('node:readline');
const pid = process.pid;
const sessionId = 'session-' + pid;
const record = row => appendFileSync('acp.jsonl', JSON.stringify({pid,...row})+'\n');
const reply = data => console.log(JSON.stringify({jsonrpc:'2.0',...data}));
let text, prompt;
record({event:'launch'});
// The peer can report both EOF and actual exit even if the container's
// init process leaves orphaned children in the zombie state.
process.stdin.once('end',()=>process.once('exit',()=>record({event:'eof-exit'})));
createInterface({input:process.stdin}).on('line', line => {
  const {id,method,params,result} = JSON.parse(line);
  if (method === 'initialize') return reply({id,result:{protocolVersion:1,agentCapabilities:{}}});
  if (method === 'session/new') return reply({id,result:{sessionId}});
  if (method === 'session/prompt') {
    prompt = id;
    text = params.prompt[0].text;
    record({event:'prompt',text});
    return reply({id:'choice',method:'session/request_permission',params:{sessionId,
      toolCall:{toolCallId:'pending',title:'Review '+text},
      options:[{kind:'allow_always',optionId:'permanent'},
        {kind:'allow_once',optionId:'once'},{kind:'reject_once',optionId:'deny'}]}});
  }
  if (id === 'choice') {
    record({event:'choice',option:result.outcome.optionId});
    if (text.includes('disconnect')) process.exit(0);
    if (text.includes('hold-until-host-exits')) return;
    return reply({id:prompt,result:{stopReason:'end_turn',text:'Confirmed '+text}});
  }
});
`;

const bot = '/api/v1/p/agistack.bot';
const plugin = '/api/v1/plugins/agistack.bot-acp';
const target = 'acp:external';
const decide = args => ({toolCalls:[{id:'decide',name:'bot_decide',arguments:args}]});
const alive = pid => {
  try { process.kill(pid,0); return true; } catch (err) {
    if (err.code === 'ESRCH') return false;
    throw err;
  }
};

test('signed ACP keeps original channels, fences duplicate decisions and never restarts an uncertain prompt',
  {timeout:releaseTimeout(600_000,3), skip:process.platform === 'win32'}, async t => {
    const kit = signedPackages();
    const mock = await startMockLlm();
    let host;
    t.after(async () => {
      await host?.stop({keepDirs:true});
      await mock.close();
      kit.cleanup();
    });
    const {workspaceDir,dataDir} = kit.options;
    kit.options.env.AGISTACK_BOT_ACP_ENDPOINTS = JSON.stringify([{
      name:'external',transport:'local_stdio',tenant_id:'default',user_id:'local-owner',
      command:process.execPath,cwd:workspaceDir,args:['-e',peer],
    }]);
    const log = join(workspaceDir,'acp.jsonl');
    const events = kind => (existsSync(log) ? readFileSync(log,'utf8').trim().split('\n').filter(Boolean)
      .map(line=>JSON.parse(line)) : []).filter(e=>e.event===kind);
    const [v1,v2,legacy] = release(kit,'bot-acp',[
      ['backend/src/policy.rs',/const PROMPT_PREFIX: &str = "";|update\("completed", text\)/g,
        match=>match.startsWith('const') ? 'const PROMPT_PREFIX: &str = "[V2] ";'
          : 'update("completed", &format!("[V2 result] {text}"))'],
    ],true);
    host = await startHost({...kit.options,extraArgs:['--local-market-dir',dirname(v1)]});
    const pid = host.child.pid;
    await kit.install(host,['llm-router','bot']);
    const get = path => host.json('GET',path);
    const post = (path,json={}) => host.json('POST',path,{json});
    const ready = async () => {
      assert.ok((await get(bot+'/capabilities')).targets.includes(target),'signed ACP endpoint is available');
    };
    const publish = async pkg => {
      const task = await installLocalPluginAndWait(host,pkg,{acceptRisk:false});
      assert.equal(task.status,'done',task.error);
      await ready();
    };
    await publish(legacy);
    assert.ok((await host.configureMockLlm(mock)).ok);
    const pending = new Set();
    mock.setDefaultTurn(({body})=>{
      const tool = body.tools?.find(t=>t.function?.name==='bot_decide');
      const actions = tool?.function.parameters.properties.action.enum || [];
      // Recovery may review a previous root in parallel. Match each new
      // delegation by its request, never by the order of model calls.
      if (actions.includes('delegate')) {
        const input = JSON.stringify(body.messages);
        for (const label of pending) {
          if (!input.includes('Task '+label)) continue;
          pending.delete(label);
          return decide({action:'delegate',text:'Review',assignments:[{target,objective:label}]});
        }
      }
      if (actions.includes('wait')) return decide({action:'wait',text:''});
      return decide({action:'answer',text:'Result received',verified:true,verification:'Read peer confirmation'});
    });
    const tasks = async () => (await get(bot+'/snapshot')).tasks;
    const observe = async (select,state,label,timeoutMs=20_000) => {
      const found = await waitUntil(async ()=>{
        const row = (await tasks()).find(select);
        return [state,'failed','completed','cancelled'].includes(row?.state) && row;
      },{timeoutMs,label});
      assert.equal(found.state,state,label+' '+(found.failure?.code||found.state));
      return found;
    };
    const waitFor = (id,state) => observe(task=>task.task_id===id,state,id+' '+state);
    let warmed;
    const delegate = async label => {
      const saved = await post(bot+'/bots',{name:'ACP '+label,targets:[target]});
      pending.add(label);
      const root = await post(bot+'/messages',{message_id:'message-'+label,conversation_id:'bot:'+saved.id,text:'Task '+label});
      // Each Host restart rebuilds the model tokenizer on its first dispatch.
      const coldStart = warmed !== host && process.env.AGISTACK_E2E_TIMEOUT_MS
        ? Math.max(20_000,Math.min(DEFAULT_TIMEOUT_MS,60_000)) : undefined;
      const child = await observe(task=>task.root_task_id===root.task_id && task.target===target,
        'waiting_approval','ACP approval '+label,coldStart);
      warmed = host;
      assert.ok(child.approval_id);
      const frames = events('prompt').filter(({text})=>text.includes(label));
      assert.equal(frames.length,1);
      const command = {operation_id:'approve-'+label,action:'approve',task_id:child.task_id,
        approval_id:child.approval_id,expected_revision:child.revision};
      return {...frames[0],root:root.task_id,command};
    };
    const approve = async (pending,state='completed') => {
      const send = () => post(bot+'/control',pending.command);
      const [first,repeat] = await Promise.all([send(),send()]);
      assert.deepEqual(repeat,first);
      const conflict = await host.request('POST',bot+'/control',{json:{...pending.command,action:'deny'}});
      assert.ok([400,409].includes(conflict.status),'opposite choice must conflict');
      const task = await waitFor(pending.command.task_id,state);
      assert.deepEqual(events('choice').filter(e=>e.pid===pending.pid).map(e=>e.option),['once']);
      if (state==='completed') {
        assert.ok(task.result.includes(pending.text));
        // Both replies arrive after the active package changed. The prompt
        // and its late result must be interpreted by the same guest.
        assert.equal(task.result.startsWith('[V2 result] '),pending.text.startsWith('[V2] '));
        await waitFor(pending.root,'completed');
      }
      return first;
    };

    const prior = await delegate('initial-channel');
    // An unreviewed transport change must leave live sessions untouched.
    const denied=await installLocalPluginAndWait(host,v1,{acceptRisk:false});
    assert.equal(denied.status,'failed');
    assert.equal(denied.error,'parallel release requires additional permissions');
    assert.ok(alive(prior.pid));
    await approve(prior);
    const index='agistack-local';
    await post('/api/v1/plugins/market/indexes/refresh',{index_id:index});
    const {items}=await get('/api/v1/plugins/market/search?index_id='+index);
    const bridge='agistack.bot-acp';
    const spec=items.find(row=>row.id===bridge)?.install_spec;
    assert.ok(spec,'expected the signed ACP client in the local market');
    const {update_review:review}=await post('/api/v1/plugins/inspect',{spec});
    assert.equal(review.plugin_id,bridge);
    assert.deepEqual([...review.missing_permissions].sort(),[
      'event:handle:bot.acp.channel.v1','event:request:bot.acp.channel.v1','event:request:host.sandbox_duplex',
    ]);
    const upgrade=await post(plugin+'/update',{
      local_spec:spec,approved_review:review,target_version:review.target_version,
      expected_sha256:review.expected_sha256,
    });
    const applied=await host.pollPluginTask(upgrade.id);
    assert.equal(applied.status,'done',applied.error);
    assert.equal(applied.needs_restart,false);
    assert.equal(host.child.pid,pid);
    const installed=async ()=>(await get('/api/v1/plugins')).plugins.find(p=>p.id===bridge);
    const migrated=await installed();
    assert.equal(migrated.state,'active',migrated.last_error);
    assert.deepEqual(migrated.permissions_granted.filter(p=>p.startsWith('event:request:host.')),[
      'event:request:host.sandbox_duplex',
    ]);
    await ready();
    const original = await delegate('original-channel');
    assert.ok(!original.text.startsWith('[V2] '));
    await publish(v2);
    const newer = await delegate('second-channel');
    assert.ok(newer.text.startsWith('[V2] '));
    assert.notEqual(original.pid,newer.pid);
    assert.ok(alive(original.pid));
    await approve(original);
    assert.ok(alive(newer.pid));
    const current = await get(plugin+'/release');
    const rollback = await post(plugin+'/rollback/'+current.revision);
    const result = await host.pollPluginTask(rollback.id);
    assert.equal(result.status,'done',result.error);
    await ready();
    await approve(newer);

    const lost = await delegate('disconnect-after-choice');
    assert.ok(!lost.text.startsWith('[V2] '));
    const saved = await approve(lost,'failed');
    const db = new DatabaseSync(join(dataDir,'agistack.db'),{readOnly:true});
    let interrupted, durable;
    try {
      const latest = db.prepare(`SELECT json_extract(body,'$.dispatch') AS dispatch,
        json_extract(body,'$.receipt.status') AS status FROM plugin_journal_entries
        WHERE plugin_id='agistack.bot-acp' AND category='delegation' ORDER BY seq DESC LIMIT 1`);
      const row = latest.get();
      assert.deepEqual(JSON.parse(row.dispatch),{prompt:'sent',decision:'sent'});
      assert.equal(row.status,'unknown');
      // Also lose the Host itself before a terminal receipt. The new worker
      // can only poll the original dispatch after ownership expires.
      interrupted = await delegate('hold-until-host-exits');
      durable = await post(bot+'/control',interrupted.command);
      await waitUntil(()=>{
        const pending = latest.get();
        return pending.status===null && JSON.parse(pending.dispatch)?.decision==='sent'
          && events('choice').some(e=>e.pid===interrupted.pid && e.option==='once');
      },{label:'ACP peer receives approval before Host exit'});
      assert.ok(host.child.kill('SIGKILL'));
      await host.stop({keepDirs:true});
      await waitUntil(()=>events('eof-exit').some(e=>e.pid===interrupted.pid),
        {label:'orphaned peer exits after its input pipe closes'});
      assert.equal(latest.get().status,null);
    } finally { db.close(); }
    host = await startHost(kit.options);
    assert.ok((await host.configureMockLlm(mock)).ok);
    assert.deepEqual(await post(bot+'/control',lost.command),saved);
    assert.deepEqual(await post(bot+'/control',interrupted.command),durable);
    await waitFor(lost.command.task_id,'failed');
    await waitFor(interrupted.command.task_id,'failed');
    assert.equal(events('launch').length,5);
    assert.equal(events('choice').length,5);

    const revoked = await delegate('revoke-before-update');
    await publish(v2);
    const active = await delegate('revoke-after-update');
    assert.ok(alive(revoked.pid) && alive(active.pid));
    const grants=(await installed()).permissions_granted;
    assert.ok(grants.includes('process:acp'));
    await host.json('PUT',plugin+'/permissions',{json:{
      granted_permissions:grants.filter(grant=>grant!=='process:acp'),
    }});
    await waitUntil(()=>!alive(revoked.pid) && !alive(active.pid),
      {timeoutMs:10_000,label:'both revoked ACP processes exit'});
    assert.ok(!(await get(bot+'/capabilities')).targets.includes(target));
    assert.equal(events('launch').length,7);
    assert.equal(events('choice').length,5);
  });
