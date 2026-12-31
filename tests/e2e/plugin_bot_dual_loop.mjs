// Real signed Bot, Agent bridge and Agent Runtime packages. Only model decisions are scripted.
// The dual loop: a private Agent child runs in the inner loop while its tool
// and message milestones wake the coordinator's Observe turn in the outer loop.
import assert from 'node:assert/strict';
import {randomUUID} from 'node:crypto';
import test from 'node:test';
import {reportDelivered} from './lib/agent_delivery.mjs';
import {waitUntil} from './lib/env.mjs';
import {startHost} from './lib/host_process.mjs';
import {startMockLlm} from './lib/mock_llm.mjs';
import {signedPackages} from './lib/signed_packages.mjs';

const bot = '/api/v1/p/agistack.bot';
const target = 'agent:default';
const decide = args => ({toolCalls:[{id:randomUUID(),name:'bot_decide',arguments:args}]});
const answer = text => decide({action:'answer',text,verified:true,verification:'Checked receipts'});
const sleep = ms => new Promise(resolve => setTimeout(resolve,ms));

test('private Agent milestones wake the coordinator while the child keeps running',
  {timeout:600000}, async t => {
    const kit = signedPackages();
    const mock = await startMockLlm();
    let host;
    t.after(async () => {
      await host?.stop({keepDirs:true});
      await mock.close();
      kit.cleanup();
    });
    host = await startHost({...kit.options,skipDefaultPlugins:true});
    await kit.install(host,['llm-router','agent-runtime','tools-workspace','bot','bot-agent-bridge']);
    assert.equal((await host.configureMockLlm(mock)).ok,true);
    const post = (path,json) => host.json('POST',bot+path,{json});
    const snapshot = () => host.json('GET',bot+'/snapshot');

    const marks = [];
    let toolResultAt = 0;
    let agentDoneAt = 0;
    let release;
    const released = new Promise(resolve => { release = resolve; });
    mock.setDefaultTurn(async ({body}) => {
      const tools = body.tools?.map(x=>x.function?.name) || [];
      if (tools.includes('bot_decide')) {
        const content = body.messages.find(m=>m.role==='user').content;
        const ctx = JSON.parse(typeof content==='string' ? content : content[0].text);
        const kind = ctx.observe ? 'observe' : ((ctx.reviews?.length || ctx.review) ? 'review' : 'decide');
        marks.push({kind,at:Date.now(),request:ctx.request});
        if (ctx.introduction) return answer('I am Chief.');
        if (ctx.observe) return decide({action:'wait',text:''});
        if (kind==='review') return answer('verified dual loop');
        if (ctx.request==='dual loop work') return decide({action:'delegate',text:'Starting',
          assignments:[{target,objective:'Verify that an unbound Agent cannot list the workspace',excerpts:['dual loop work']}]});
        return answer('independent result');
      }
      const results = body.messages.filter(m=>m.role==='tool');
      if (results.length===0) return {toolCalls:[{id:'dual-list',name:'list',arguments:{path:'.'}}]};
      // The tool result is in this prompt: the child is now mid-turn. Hold it
      // so the coordinator must react to the milestone, not to completion.
      toolResultAt ||= Date.now();
      await Promise.race([released,sleep(30000)]);
      if (results.length===1) {
        assert.equal(results[0].tool_call_id,'dual-list');
        assert.match(JSON.stringify(results[0].content),/unknown or undeclared tool|UNKNOWN_TOOL/i);
        return reportDelivered(body,'dual-delivery');
      }
      assert.equal(results.at(-1).tool_call_id,'dual-delivery');
      agentDoneAt = Date.now();
      return {text:'agent finished dual loop'};
    });

    const chief = await post('/bootstrap',{});
    const conversation = 'bot:'+chief.id;
    const send = text => post('/messages',{message_id:randomUUID(),conversation_id:conversation,text});
    const root = (await send('dual loop work')).task_id;
    const child = await waitUntil(async () => (await snapshot()).tasks
      .find(r=>r.root_task_id===root && r.target===target),{timeoutMs:30000,label:'agent child'});

    // Milestone: the finished tool call reaches the coordinator long before
    // the 30 s ordinary progress coalescing window and before completion.
    const observed = await waitUntil(() => toolResultAt &&
      marks.find(m=>m.kind==='observe' && m.at>=toolResultAt),
    {timeoutMs:10000,intervalMs:50,label:'milestone Observe'});
    assert.ok(observed.at-toolResultAt < 5000, `Observe ${observed.at-toolResultAt}ms after tool result`);
    const running = (await snapshot()).tasks.find(r=>r.task_id===child.task_id);
    assert.notEqual(running.state,'completed');
    assert.match(running.progress,/list/);

    // An independent request is still answered while the child is held.
    const sideStart = Date.now();
    const side = (await send('independent question')).task_id;
    const sideDone = await waitUntil(async () => {
      const row = (await snapshot()).tasks.find(r=>r.task_id===side);
      return row?.state==='completed' && row;
    },{timeoutMs:15000,intervalMs:50,label:'independent answer'});
    assert.ok(sideDone.result.includes('independent result'));
    assert.ok(Date.now()-sideStart < 10000);

    // Completion still drives Review and closes the root.
    release();
    const done = await waitUntil(async () => {
      const row = (await snapshot()).tasks.find(r=>r.task_id===root);
      return ['completed','failed','cancelled'].includes(row?.state) && row;
    },{timeoutMs:30000,intervalMs:50,label:'root terminal state'});
    assert.equal(done.state,'completed',done.source_failure?.code ?? done.failure?.code);
    assert.ok(done.result.includes('verified dual loop'));
    const review = marks.find(m=>m.kind==='review' && m.at>=agentDoneAt);
    assert.ok(review, 'Review after child completion');
    assert.ok(review.at-agentDoneAt < 5000, `Review ${review.at-agentDoneAt}ms after completion`);
    // Storm guard: one held child produced a bounded number of Observe turns.
    assert.ok(marks.filter(m=>m.kind==='observe').length <= 4,
      JSON.stringify(marks.map(m=>m.kind)));
  });
