// Exercise the signed Bot protocol and a real private Agent using a disposable model.
import assert from 'node:assert/strict';
import {randomUUID} from 'node:crypto';
import {dirname} from 'node:path';
import test from 'node:test';
import {reportDelivered} from './lib/agent_delivery.mjs';
import {waitUntil} from './lib/env.mjs';
import {startHost} from './lib/host_process.mjs';
import {startMockLlm} from './lib/mock_llm.mjs';
import {installLocalPluginAndWait} from './lib/scenario_helpers.mjs';
import {signedPackages,releaseTimeout} from './lib/signed_packages.mjs';
import {release} from './lib/stream_upgrade.mjs';

const target = 'agent:default';
const bot = '/api/v1/p/agistack.bot';
const bridge = 'agistack.bot-agent-bridge';
const control = '/api/v1/plugins/'+bridge;
const marker = 'Agent V2: ';

test('agent bridge keeps private turns and typed approvals separate during publication and rollback',
  {timeout:releaseTimeout(600_000,5)}, async t => {
    const kit = signedPackages();
    const mock = await startMockLlm();
    let host;
    t.after(async()=>{
      await host?.stop({keepDirs:true});
      await mock.close();
      kit.cleanup();
    });
    const [v1,v2,legacy] = release(kit,'bot-agent-bridge',[
      ['backend/src/policy.rs','const MESSAGE_PREFIX: &str = "";','const MESSAGE_PREFIX: &str = "Agent V2: ";'],
    ],true);
    const [core1,core2] = release(kit,'bot',[
      ['backend/src/policy.rs','let system = instruction(observe, direct || report);','$& let system = format!("[core 2] {system}");'],
    ],false);
    const coreControl = '/api/v1/plugins/agistack.bot';
    host = await startHost({...kit.options,skipDefaultPlugins:true,extraArgs:['--local-market-dir',dirname(v1)]});
    const pid = host.child.pid;
    const get = url => host.json('GET',url);
    const post = (url,json) => host.json('POST',url,{json});
    const publish = async (pkg,path=control) => {
      const result = await installLocalPluginAndWait(host,pkg,{acceptRisk:false});
      assert.equal(result.status,'done',result.error);
      assert.equal(result.needs_restart,false);
      assert.equal(host.child.pid,pid);
      return get(path+'/release');
    };
    await kit.install(host,['llm-router']);
    const firstCore = await publish(core1,coreControl);
    const seeded=await installLocalPluginAndWait(host,legacy,{acceptRisk:false});
    assert.equal(seeded.status,'done',seeded.error);
    const ready = async () => (await get(bot+'/capabilities')).targets.includes(target);
    assert.equal(await ready(),false,'without Agent the bridge cannot advertise a private target');
    await kit.install(host,['agent-runtime','tools-workspace']);
    assert.equal((await host.configureMockLlm(mock)).ok,true);
    assert.equal(await ready(),true);

    const traces = new Map();
    const pending = new Set();
    const cores = new Map();
    const decide = args => ({toolCalls:[{id:randomUUID(),name:'bot_decide',arguments:args}]});
    mock.setDefaultTurn(({body})=>{
      const tool = body.tools?.find(t=>t.function?.name==='bot_decide');
      const prompt = JSON.stringify(body.messages);
      if (tool) {
        const allowed = tool.function.parameters.properties.action.enum;
        if (allowed.includes('delegate')) {
          for (const tag of pending) {
            if (!prompt.includes('Request '+tag)) continue;
            pending.delete(tag);
            cores.set(tag,prompt.includes('[core 2] '));
            return decide({action:'delegate',text:'Check '+tag,assignments:[
              {target,objective:'objective-'+tag},
            ]});
          }
        }
        if (allowed.includes('wait')) return decide({action:'wait',text:''});
        return decide({action:'answer',text:'Review complete',verified:true,verification:'Checked private answer'});
      }
      const tag = [...traces.keys()].find(key=>prompt.includes('objective-'+key));
      if (!tag) return {text:'Unexpected private turn'};
      const log = traces.get(tag);
      log.push(prompt);
      if (log.length===1) {
        return {toolCalls:[{id:'ask-'+tag,name:'ask_user',arguments:{question:'Confirm '+tag+'?'}}]};
      }
      if (log.length===2) {
        const answer=body.messages.find(m=>m.role==='tool' && m.tool_call_id==='ask-'+tag);
        assert.ok(JSON.stringify(answer?.content ?? '').includes('answer-'+tag));
        return reportDelivered(body,'delivery-'+tag);
      }
      return {text:'private-result-'+tag};
    });
    const task = async root => (await get(bot+'/snapshot')).tasks
      .find(entry=>entry.root_task_id===root && entry.target===target);
    const waitFor = async (root,status) => {
      let seen;
      try {
        return await waitUntil(async()=>{
          seen = await task(root);
          return seen?.state===status && seen;
        },{timeoutMs:20000,label:'private Agent task '+status});
      } catch {
        throw new Error('Expected '+status+', got '+(seen?.state ?? 'no task')+
          ', cause '+(seen?.source_failure?.code ?? seen?.failure?.code ?? 'unknown')+
          ', private call counts '+JSON.stringify([...traces.values()].map(items=>items.length)));
      }
    };
    const delegate = async (tag,second=false) => {
      traces.set(tag,[]);
      const created = await post(bot+'/bots',{name:'Agent '+tag,targets:[target]});
      pending.add(tag);
      const receipt=await post(bot+'/messages',{
        message_id:'msg-'+tag,conversation_id:'bot:'+created.id,text:'Request '+tag,
      });
      const waiting=await waitFor(receipt.task_id,'waiting_approval');
      assert.ok(waiting.approval_id);
      assert.ok(waiting.approval_text.includes('Confirm '+tag+'?'));
      const calls=traces.get(tag);
      assert.equal(calls.length,1);
      assert.equal(calls[0].includes(marker+'objective-'+tag),second);
      return {root:receipt.task_id,tag,waiting};
    };
    const vote = ({waiting,tag}) => ({
      operation_id:randomUUID(), action:'approve',approval_id:waiting.approval_id,
      task_id:waiting.task_id,expected_revision:waiting.revision,text:'answer-'+tag,
    });
    const approve = async run => {
      const command=vote(run);
      const send = () => post(bot+'/control',command);
      const [first,repeat] = await Promise.all([send(),send()]);
      assert.deepEqual(repeat,first);
      const done = await waitFor(run.root,'completed');
      assert.ok(done.result.includes('private-result-'+run.tag));
      assert.equal(traces.get(run.tag).length,3);
      assert.ok(traces.get(run.tag)[2].includes('delivery-'+run.tag));
      for (const turn of traces.get(run.tag).slice(1)) {
        assert.ok(turn.includes('answer-'+run.tag));
        for (const tag of traces.keys()) {
          if (tag!==run.tag) assert.ok(!turn.includes('objective-'+tag),'cross-session prompt');
        }
      }
      assert.deepEqual(await send(),first);
      assert.equal(traces.get(run.tag).length,3);
    };

    const prior=await delegate('initial');
    // The new transport needs an additional permission. A normal install
    // must refuse the change and leave the old pending approval usable.
    const denied=await installLocalPluginAndWait(host,v1,{acceptRisk:false});
    assert.equal(denied.status,'failed');
    assert.equal(denied.error,'parallel release requires additional permissions');
    // Switching the transport drains the legacy service first. Once the
    // process guest owns the protocol, active approvals survive publication.
    await approve(prior);
    const index='agistack-local';
    await post('/api/v1/plugins/market/indexes/refresh',{index_id:index});
    const {items}=await get('/api/v1/plugins/market/search?index_id='+index);
    const spec=items.find(row=>row.id===bridge)?.install_spec;
    assert.ok(spec,'expected the signed bridge in the local market');
    const {update_review:review}=await post('/api/v1/plugins/inspect',{spec});
    assert.equal(review.plugin_id,bridge);
    assert.deepEqual(review.missing_permissions,['event:request:host.task']);
    const upgrade=await post(control+'/update',{
      local_spec:spec,approved_review:review,target_version:review.target_version,
      expected_sha256:review.expected_sha256,
    });
    const applied=await host.pollPluginTask(upgrade.id);
    assert.equal(applied.status,'done',applied.error);
    assert.equal(applied.needs_restart,false);
    assert.equal(host.child.pid,pid);
    const release1=await get(control+'/release');
    const migrated=(await get('/api/v1/plugins')).plugins.find(p=>p.id===bridge);
    assert.equal(migrated.state,'active',migrated.last_error);
    assert.deepEqual(migrated.permissions_granted.filter(p=>p.startsWith('event:request:host.')),[
      'event:request:host.task',
    ]);
    assert.equal(await ready(),true,'the reviewed bridge must discover the same private Agent');
    const original=await delegate('original');
    const release2=await publish(v2);
    assert.equal(release2.previous_artifact,release1.artifact);
    const current=await delegate('current',true);
    assert.notEqual(original.waiting.task_id,current.waiting.task_id);
    assert.notEqual(original.waiting.approval_id,current.waiting.approval_id);
    const mixed = {...vote(original),approval_id:current.waiting.approval_id};
    assert.equal((await host.request('POST',bot+'/control',{json:mixed})).ok,false);
    assert.equal((await task(original.root)).approval_id,original.waiting.approval_id);
    await approve(original);
    assert.equal((await task(current.root)).approval_id,current.waiting.approval_id);
    const rollback=await post(control+'/rollback/'+release2.revision);
    const rolled=await host.pollPluginTask(rollback.id);
    assert.equal(rolled.status,'done',rolled.error);
    assert.equal((await get(control+'/release')).artifact,release1.artifact);
    const restored=await delegate('restored');
    await approve(current);
    assert.equal((await task(restored.root)).approval_id,restored.waiting.approval_id);

    // Move the scheduler with a private Agent suspended. Its replies must
    // remain reachable through the original bridge and session in both directions.
    const nextCore=await publish(core2,coreControl);
    assert.equal(nextCore.previous_artifact,firstCore.artifact);
    const upgraded=await delegate('upgraded');
    assert.equal(cores.get('restored'),false);
    assert.equal(cores.get('upgraded'),true);
    // Even fast hosts must exercise a bridge heartbeat before voting with the original card.
    const refreshed = await waitUntil(async()=>{
      const latest = await task(restored.root);
      return latest?.last_heartbeat_ms > (restored.waiting.last_heartbeat_ms ?? 0) && latest;
    },{timeoutMs:20000,intervalMs:250,label:'private Agent heartbeat during approval'});
    assert.equal(refreshed.approval_id,restored.waiting.approval_id);
    assert.equal(refreshed.revision,restored.waiting.revision);
    await approve(restored);
    const reverse=await post(coreControl+'/rollback/'+nextCore.revision);
    const back=await host.pollPluginTask(reverse.id);
    assert.equal(back.status,'done',back.error);
    assert.equal((await get(coreControl+'/release')).artifact,firstCore.artifact);
    await approve(upgraded);
    const revoked=await delegate('revoked');
    assert.equal(cores.get('revoked'),false);

    // A user revocation differs from a release change. Old execution grants
    // must not restore the decision channel or submit anything after disable.
    const grants=(await get('/api/v1/plugins')).plugins.find(p=>p.id===bridge).permissions_granted;
    const setGrants=granted_permissions=>host.json('PUT',control+'/permissions',{json:{granted_permissions}});
    await setGrants(grants.filter(g=>g!=='event:request:agent.command.resolve_approval'));
    assert.equal(await ready(),false);
    await host.request('POST',bot+'/control',{json:vote(revoked)});
    await waitFor(revoked.root,'failed');
    await setGrants(grants);
    assert.equal(await ready(),true);
    const disabled=await delegate('disabled');
    const toggle=enabled=>post(control+'/toggle',{enabled,cascade:false});
    await toggle(false);
    assert.equal(await ready(),false);
    const offline=await host.request('POST',bot+'/control',{json:vote(disabled)});
    assert.equal(offline.ok,false,'a disabled bridge must not accept a decision');
    await toggle(true);
    assert.equal(await ready(),true);
    await waitFor(disabled.root,'failed');
    assert.equal(traces.get('revoked').length,1);
    assert.equal(traces.get('disabled').length,1);
    assert.equal(host.child.pid,pid);
  });
