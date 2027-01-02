// Each request traverses Workflows -> Agent Runtime -> model and back to
// persisted workflow output. Do not retry a failed operation during a swap.
import assert from 'node:assert/strict';
import {randomUUID} from 'node:crypto';

const base = '/api/v1/p/agistack.workflows';
const path = base+'/workflows';
const limit = 30000;
const interval = 500;

export async function workflowContinuity(replicas, mock) {
  const id = 'handoff-' + randomUUID();
  const post = ({host,auth},url,json,timeoutMs=limit) => host.json('POST',url,{auth,json,timeoutMs});
  await post(replicas[0],path,{id,name:'Agent handoff',steps:[
    {kind:'agent_prompt',id:'ask',prompt:'Relay {{input.code}}'},
  ]});
  const runs = new Map();
  const seen = [];
  const sent = [];
  let issued = 0;
  function answer({body}) {
    const tag = JSON.stringify(body.messages).match(/handoff-[a-f0-9-]+-seq-\d+-end/)?.[0];
    seen.push(tag);
    return {text:'done-'+tag};
  }
  mock.setDefaultTurn(answer);
  async function measured(index,code,scheduled,operation) {
    try {
      return await operation();
    } catch (cause) {
      const elapsed = Math.round(performance.now()-scheduled);
      throw new Error('Workflow '+code+' replica='+index+' elapsedMs='+elapsed+
        ' issued='+issued+' sent='+sent.length+' observed='+seen.length+' completed='+runs.size+
        ' '+cause.message,{cause});
    }
  }
  async function prepare(index,scheduled=performance.now()) {
    const replica = replicas[index];
    const started = performance.now();
    const code = id+'-seq-'+issued+'-end';
    issued++;
    const session_id = await measured(index,code,scheduled,async () => {
      const budget = scheduled+limit-started;
      assert.ok(budget>0,'workflow sample missed its deadline');
      const session = await post(replica,'/api/v1/p/agistack.agent-runtime/sessions',
        {title:'Handoff'},budget);
      assert.ok(session.session_id);
      return session.session_id;
    });
    const ready = performance.now();
    async function runWorkflow(paused) {
      const deadline = scheduled+limit+paused;
      const remaining = deadline-performance.now();
      assert.ok(remaining>0,'session creation stalled during '+code);
      sent.push(code);
      const run = await post(replica,path+'/'+id+'/run',{session_id,input:{code}},remaining);
      const finished = performance.now();
      assert.equal(run.session_id,session_id);
      assert.equal(run.workflow_id,id);
      assert.ok(run.run_id && !runs.has(run.run_id));
      if (run.status!=='completed') {
        const events = await replica.get('/api/v1/p/agistack.agent-runtime/sessions/'+session_id+'/events');
        const types = events.map(e=>e.event_type ?? e.payload?.type);
        assert.fail(JSON.stringify({code,observed:seen.includes(code),types,steps:run.steps}));
      }
      assert.deepEqual(run.steps.map(s=>s.output),['done-'+code]);
      assert.ok(finished<deadline,'consumer stalled during '+code);
      const record = {index,session_id,code,started,finished,latency:finished-scheduled-paused};
      runs.set(run.run_id,record);
      return record;
    }
    return (queued=false) => {
      // Charge the scheduled start, session creation and full workflow to one
      // budget. Only the deliberate wait with a stopped peer is excluded.
      const paused = queued ? performance.now()-ready : 0;
      return measured(index,code,scheduled+paused,()=>runWorkflow(paused));
    };
  }
  const sample = async (index,scheduled) => (await prepare(index,scheduled))();
  async function checkBoth() {
    await Promise.all(replicas.map((_,index)=>sample(index)));
    // Calls on different connections may overlap. Every sequence number must
    // have exactly one matching model request and one completed workflow.
    assert.deepEqual([...seen].sort(),[...sent].sort(),'missing or replayed consumer request');
    assert.equal(runs.size,sent.length);
  }
  async function readBack() {
    await Promise.all(replicas.map(async (replica,index)=>{
      for (const [runId,{session_id,code}] of runs) {
        await measured(index,code,performance.now(),async () => {
          const rows = await replica.get(base+'/runs?session_id='+encodeURIComponent(session_id));
          // Each invocation has its own session. Also reject an extra run that
          // would otherwise be hidden by looking up only the expected ID.
          assert.equal(rows.length,1,'expected exactly one persisted workflow');
          const [row] = rows;
          assert.equal(row.run_id,runId);
          assert.equal(row.workflow_id,id);
          assert.equal(row.session_id,session_id);
          assert.equal(row.status,'completed');
          assert.deepEqual(row.steps.map(s=>s.output),['done-'+code]);
        });
      }
    }));
  }

  // Schedule against a fixed clock. Neither a slow session nor an unfinished
  // workflow is allowed to postpone the next request or hide a sampling gap.
  async function during(operation) {
    const pending = [];
    const schedules = [];
    let failure;
    function start(index,first) {
      const schedule = {index,times:[]};
      schedules.push(schedule);
      let due = performance.now();
      function tick(queued) {
        if (failure) return;
        const now = performance.now();
        schedule.times.push(now);
        // Early timer callbacks cannot borrow time from a future tick.
        // Late callbacks still pay the full scheduling delay.
        const request = queued ? queued() : sample(index,Math.min(now,due));
        pending.push(request.catch(error=>{failure ??= error;}));
        due += interval;
        schedule.timer = setTimeout(tick,Math.max(0,Math.ceil(due-performance.now())));
        return request;
      }
      return tick(first);
    }
    let result;
    try {
      result = await operation(start);
    } finally {
      const end = performance.now();
      for (const schedule of schedules) {
        clearTimeout(schedule.timer);
        schedule.times.push(end);
      }
      await Promise.all(pending);
    }
    if (failure) throw failure;
    for (const {index,times} of schedules) {
      const gap = Math.max(...times.slice(1).map((time,i)=>time-times[i]));
      console.log('Workflow sampling',{index,count:times.length-1,maxGapMs:Math.round(gap)});
      assert.ok(gap<5*interval,'gap in scheduled workflow requests on replica '+index);
    }
    await checkBoth();
    return result;
  }
  await checkBoth();
  return {
    async catchUp(pause,publish,synced) {
      const send = await prepare(1);
      return during(async start=>{
        let queued;
        const target = await pause(async () => {
          // Complete the first scheduled request inside even a short pause.
          const healthy = start(0);
          const [revision] = await Promise.all([publish(),healthy]);
          // Queue the first peer request immediately before SIGCONT. Each
          // replica's next tick stays one interval after its first request.
          queued = start(1,()=>send(true));
          return revision;
        });
        await Promise.all([synced(target),queued]);
        return target;
      });
    },
    async rollback(publish,confirm) {
      const status = async replica => (await replica.get('/api/v1/plugins')).cluster_sync;
      const before = (await status(replicas[0])).desired_revision;
      const submit = await Promise.all(replicas.map((_,index)=>prepare(index)));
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
        await during(async start => {
          start(0);
          start(1);
          const publishing = performance.now();
          const target = await confirm(await publish());
          assert.equal(target,before+1,'rollback transaction revision');
          const views = await Promise.all(replicas.map(status));
          for (const sync of views) {
            assert.equal(sync.status,'synced');
            assert.equal(sync.desired_revision,target);
            assert.deepEqual(sync.replicas.map(r=>r.applied_revision),[target,target],'applied revision');
          }
          const confirmed = performance.now();
          gate.resolve();
          const requests = await pending;
          for (const {started,finished} of requests) {
            assert.ok(started<publishing && publishing<confirmed && confirmed<finished,
              'workflow did not span rollback publication and application');
          }
          const applied = views[0].replicas.map(r=>[r.replica_id,r.applied_revision]);
          const windows = requests.map(({index,started,finished})=>({index,started,finished}));
          console.log('Workflow rollback',{before,target,applied,publishing,confirmed,windows});
        });
      } finally {
        gate.resolve();
      }
      await readBack();
    },
    async finish() {
      await checkBoth();
      await readBack();
      mock.setDefaultTurn({text:'mock-default-response'});
      const maxLatencyMs = Math.ceil(Math.max(...[...runs.values()].map(run=>run.latency)));
      console.log('Verified numbered workflows on both replicas',{calls:runs.size,maxLatencyMs});
    },
  };
}
