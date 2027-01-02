// Each request traverses Workflows -> Agent Runtime -> model and back to
// persisted workflow output. Do not retry a failed operation during a swap.
import assert from 'node:assert/strict';
import {randomUUID} from 'node:crypto';
import {setTimeout as delay} from 'node:timers/promises';

export async function workflowContinuity(replicas, mock) {
  const path = '/api/v1/p/agistack.workflows/workflows';
  const id = 'handoff-' + randomUUID();
  const limit = 30000;
  const post = ({host,auth},url,json) => host.json('POST',url,{auth,json,timeoutMs:limit});
  await post(replicas[0],path,{id,name:'Agent handoff',steps:[
    {kind:'agent_prompt',id:'ask',prompt:'Relay {{input.code}}'},
  ]});
  const runs = new Set();
  const seen = [];
  const sent = [];
  function answer({body}) {
    const tag = JSON.stringify(body.messages).match(/handoff-[a-f0-9-]+-seq-\d+-end/)?.[0];
    seen.push(tag);
    return {text:'done-'+tag};
  }
  mock.setDefaultTurn(answer);
  async function prepare(replica) {
    const {session_id} = await replica.host.createSession({title:'Handoff'},replica.auth);
    return async () => {
      const code = id+'-seq-'+sent.length+'-end';
      sent.push(code);
      const started = performance.now();
      const run = await post(replica,path+'/'+id+'/run',{session_id,input:{code}});
      assert.equal(run.session_id,session_id);
      assert.ok(run.run_id && !runs.has(run.run_id));
      runs.add(run.run_id);
      if (run.status!=='completed') {
        const events = await replica.get('/api/v1/p/agistack.agent-runtime/sessions/'+session_id+'/events');
        const types = events.map(e=>e.event_type ?? e.payload?.type);
        assert.fail(JSON.stringify({code,observed:seen.includes(code),types,steps:run.steps}));
      }
      assert.deepEqual(run.steps.map(s=>s.output),['done-'+code]);
      assert.ok(performance.now()-started<limit,'consumer stalled during '+code);
    };
  }
  const sample = async replica => (await prepare(replica))();
  const checkBoth = async () => {
    await Promise.all(replicas.map(sample));
    // Calls on different connections may overlap. Every sequence number must
    // have exactly one matching model request and one completed workflow.
    assert.deepEqual([...seen].sort(),[...sent].sort(),'missing or replayed consumer request');
    assert.equal(runs.size,sent.length);
  };
  async function during(operation, firstRequest) {
    let done = false;
    const moving = operation().finally(()=>{done=true;});
    // Keep submitting independently of the queued request and the other
    // replica. Bound concurrent work, and fail even a single stalled turn.
    async function pump(replica) {
      do {
        await sample(replica);
        await delay(150);
      } while (!done);
    }
    await Promise.all([moving,firstRequest,...replicas.map(pump)]);
    await checkBoth();
  }
  await checkBoth();
  const first = await prepare(replicas[1]);
  return {
    // Start a request while the peer is paused, immediately before SIGCONT.
    // Observe the same request after resume, even if it failed very early.
    queued() {
      const response = first();
      response.catch(()=>{});
      return response;
    },
    during,
    async rollback(publish, confirm) {
      // Even a fast local rollback must cross a real consumer invocation on
      // each replica. Hold both upstream replies until the server accepts it.
      const submit = await Promise.all(replicas.map(prepare));
      const gate = Promise.withResolvers();
      const entered = submit.map(() => Promise.withResolvers());
      mock.enqueueTurns(entered.map(ready => async request => {
        const response = answer(request);
        ready.resolve();
        await gate.promise;
        return response;
      }));
      const pending = Promise.all(submit.map(send => send()));
      try {
        const held = await Promise.race([
          Promise.all(entered.map(ready => ready.promise)).then(() => true),
          pending.then(() => false),
        ]);
        assert.ok(held,'workflows bypassed the model gate');
        await during(async () => {
          const task = await publish();
          gate.resolve();
          await confirm(task);
        }, pending);
      } finally {
        gate.resolve();
      }
    },
    async finish() {
      await checkBoth();
      mock.setDefaultTurn({text:'mock-default-response'});
      console.log('Completed',sent.length,'numbered Workflows → Agent calls through catch-up and rollback');
    },
  };
}
