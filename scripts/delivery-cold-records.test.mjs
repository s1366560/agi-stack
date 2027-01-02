import assert from 'node:assert/strict';
import test from 'node:test';
import {businessProbe} from '../tests/e2e/lib/public_upgrade_probes.mjs';

async function probe(name,options) {
  const checks = [];
  const run = await businessProbe({
    id:'agistack.'+name,profile:'cloud',sessionId:'original-session',delivery:true,
    onRestore:check=>checks.push(check),...options,
  });
  return {run,async restore(get,post) {
    assert.ok(checks.length,'missing cold check');
    for (const check of checks) await check(get,post);
  }};
}

test('a fresh replica must see both original device IDs and names',async () => {
  const devices = [];
  const get = async path => path.endsWith('/devices') ? {devices} :
    {runtime_profile:'cloud',connected:false,tunnel_state:'server_mode'};
  const options = {get,post:async (_path,device)=>{
    devices.push(device);
    return device;
  }};
  const first = await probe('cloud-edge',options);
  const second = await probe('cloud-edge',options);
  await first.run('original');
  await second.run('original');
  assert.notEqual(devices[0].device_id,devices[1].device_id);
  await first.restore(get);
  await second.restore(get);
  const copy = structuredClone(devices);
  copy[0].device_name = 'unrelated';
  await assert.rejects(first.restore(async ()=>({devices:copy})),/device/);
});

test('cold workflows read the original run before re-executing its exact definition',async () => {
  let definition;
  const host = {async request(_method,_path,{json}) {
    definition = {...json,step_count:1};
    return {status:200,json:definition,text:''};
  }};
  const runs = [];
  const post = async (path,body) => {
    assert.equal(path,'/api/v1/p/agistack.workflows/workflows/'+definition.id+'/run');
    assert.equal(body.session_id,'original-session');
    const run = {workflow_id:definition.id,run_id:'run-'+runs.length,session_id:body.session_id,
      status:'completed',steps:[{output:'42'}]};
    runs.push(run);
    return run;
  };
  const workflows = await probe('workflows',{host,post});
  await workflows.run('original');
  const get = async path => {
    if (path.endsWith('/workflows')) return [definition];
    assert.ok(path.endsWith('/runs?session_id=original-session'));
    return structuredClone(runs);
  };
  await assert.rejects(workflows.restore(async path=>path.endsWith('/workflows')?[definition]:[],post),
    /persisted run/);
  assert.equal(runs.length,1);
  await workflows.restore(get,post);
  assert.equal(runs.length,2);
});

function tools(reply) {
  const events = [];
  return {
    mock:{enqueueTurns([{toolCalls:[call]}]) {
      const text = JSON.stringify(reply(call));
      events.push({event_type:'tool_result',payload:{
        call_id:call.id,is_error:false,content:[{text}],
      }});
    }},
    get:async ()=>events,
    post:async ()=>({reason:'completed'}),
  };
}

test('a cold session must reconstruct the original team tasks',async () => {
  const tasks = [];
  const board = await probe('subagent-team',tools(call=>{
    if (call.name==='team_task_list') return {tasks};
    const task = {...call.arguments,status:'pending',revision:1};
    tasks.push(task);
    return task;
  }));
  await board.run('original');
  await board.run('updated');
  await board.run('rollback');
  const snapshot = {session_id:'original-session',team_tasks:structuredClone(tasks)};
  const read = async path => {
    assert.equal(path,'/api/v1/p/agistack.agent-runtime/sessions/original-session');
    return snapshot;
  };
  await board.restore(read);
  snapshot.team_tasks[1].subject = 'changed';
  await assert.rejects(board.restore(read),/team task updated/);
});

test('a restored plan with the right title must also preserve its body and approval state',async () => {
  let plan;
  const service = tools(call=>{
    plan = {session_id:'original-session',version:1,status:'pending_approval',...call.arguments};
    return {};
  });
  const plans = await probe('plan-todo',{...service,host:{json:async ()=>({})},
    get:async path=>path.endsWith('/plan')?structuredClone(plan):service.get(path)});
  await plans.run('original');
  await plans.restore(async ()=>plan);
  await assert.rejects(plans.restore(async ()=>({...plan,content_markdown:'changed'})),/changed/);
  await assert.rejects(plans.restore(async ()=>({...plan,status:'approved'})),/approved/);
});
