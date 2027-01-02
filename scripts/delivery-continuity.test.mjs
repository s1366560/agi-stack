import assert from 'node:assert/strict';
import test from 'node:test';
import {setTimeout as delay} from 'node:timers/promises';
import {workflowContinuity} from '../tests/e2e/lib/delivery_continuity.mjs';

function fixture() {
  const turns = [];
  let respond;
  const mock = {
    setDefaultTurn(value) { respond = value; },
    enqueueTurns(values) { turns.push(...values); },
  };
  let sessions = 0;
  const stored = new Map();
  const reads = [0,0,0];
  const state = {revision:3,applied:[3,3],held:0,paused:false,writes:0,calls:[]};
  const replica = index => ({
    async get(path) {
      if (path==='/api/v1/plugins') {
        return {cluster_sync:{status:'synced',desired_revision:state.revision,
          replicas:state.applied.map((applied_revision,i)=>({replica_id:'replica-'+i,applied_revision}))}};
      }
      assert.match(path,/^\/api\/v1\/p\/agistack\.workflows\/runs\?session_id=/);
      reads[index]++;
      const record = stored.get(path.split('=')[1]);
      return record ? [record] : [];
    },
    host:{
      async json(method,path,{json,timeoutMs}) {
        assert.equal(method,'POST');
        if (path.endsWith('/workflows')) return {};
        if (path.endsWith('/sessions')) {
          assert.ok(index!==1 || !state.paused,'sent fresh session to a stopped peer');
          assert.ok(timeoutMs<=30001,'session creation must use the workflow deadline');
          if (state.fail==='session') throw new Error('HTTP 503');
          return {session_id:'session-'+(++sessions)};
        }
        state.calls.push([index,state.paused]);
        if (state.fail==='run') throw new Error('HTTP 409');
        if (state.paused && index===0) {
          state.writes++;
          await state.gate?.promise;
        }
        const pending = turns.shift();
        if (pending) state.held++;
        const reply = await (pending ?? respond)({body:{messages:[json.input.code]}});
        if (pending) state.held--;
        const record = {run_id:'run-'+json.session_id,session_id:json.session_id,
          workflow_id:path.split('/').at(-2),status:'completed',steps:[{output:reply.text}]};
        stored.set(record.session_id,record);
        return record;
      },
    },
  });
  return {mock,state,stored,reads,replica,replicas:[replica(0),replica(1)]};
}

test('a successful workflow response cannot substitute for persisted runs',async () => {
  const {mock,replicas,stored} = fixture();
  const continuity = await workflowContinuity(replicas,mock);
  stored.clear();
  await assert.rejects(continuity.finish(),/persisted workflow/);
});

test('pause and resume each launch one initial sample, then check both replicas after sync',async () => {
  const {mock,replicas,state} = fixture();
  const continuity = await workflowContinuity(replicas,mock);
  state.calls.length = 0;
  const pause = async run => {
    state.paused = true;
    try { return await run(); }
    finally { state.paused = false; }
  };
  await continuity.catchUp(pause,async () => 3,async () => {
    await Promise.resolve();
    assert.deepEqual(state.calls,[[0,true],[1,true]]);
  });
  assert.deepEqual(state.calls,[[0,true],[1,true],[0,false],[1,false]]);
});

test('session and workflow failures identify the sample, time and counts without retrying',async () => {
  for (const phase of ['session','run']) {
    const {mock,replicas,state} = fixture();
    const continuity = await workflowContinuity(replicas,mock);
    state.fail = phase;
    await assert.rejects(continuity.catchUp(async run => run(),async () => 3,async () => {}),err => {
      assert.match(err.message,/handoff-[a-f0-9-]+-seq-\d+-end/);
      assert.match(err.message,/elapsedMs=\d+ .*observed=2 completed=2/);
      if (phase==='session') {
        assert.match(err.message,/replica=1 .*sent=2 .*HTTP 503/);
      } else {
        assert.match(err.message,/replica=0 .*sent=3 .*HTTP 409/);
      }
      return true;
    });
    assert.equal(state.calls.length,phase==='session'?2:3);
  }
});

test('scheduled workflows cover writes and remain held until both replicas apply rollback',async () => {
  const {mock,replicas,state,stored,reads,replica} = fixture();
  const continuity = await workflowContinuity(replicas,mock);
  const pause = async operation => {
    state.paused = true;
    state.gate = Promise.withResolvers();
    try { return await operation(); }
    finally { state.paused = false; }
  };
  await continuity.catchUp(pause,async () => {
    try {
      await delay(1100);
      assert.ok(state.writes>=3,'earlier requests blocked scheduled samples during writes');
      return 3;
    } finally {
      state.gate.resolve();
    }
  },async target => assert.equal(target,3));
  await continuity.rollback(async () => {
    assert.equal(state.held,2);
    return {id:'rollback'};
  },async job => {
    assert.equal(job.id,'rollback');
    state.revision = 4;
    state.applied[0] = 4;
    await delay(5);
    assert.equal(state.held,2);
    state.applied[1] = 4;
    return 4;
  });
  assert.equal(state.held,0);
  const warm = stored.size;
  assert.deepEqual(reads,[warm,warm,0]);
  replicas[1] = replica(2);
  await continuity.finish();
  assert.deepEqual(reads,[warm+stored.size,warm,stored.size]);
});

test('one lagging replica invalidates the rollback overlap',async () => {
  const {mock,state,replicas} = fixture();
  const continuity = await workflowContinuity(replicas,mock);
  await assert.rejects(continuity.rollback(async () => ({}), async () => {
    state.revision = 4;
    state.applied[0] = 4;
    return 4;
  }),/applied revision/);
});
