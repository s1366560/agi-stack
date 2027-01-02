// Exercise failed desired-state writes, missed revisions and old Cloud layouts
// in the disposable project created by plugin_cloud_delivery.mjs.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {setTimeout as delay} from 'node:timers/promises';
import {api, children, control, digest, envelope, prefix} from './delivery_catalog.mjs';
import {waitUntil} from './env.mjs';
import {workflowContinuity} from './delivery_continuity.mjs';
import {verifyAliasChanges,verifyProviderChanges} from './delivery_dependencies.mjs';
import {verifyCatalogTransitions} from './delivery_transitions.mjs';
import {signalReplica} from './delivery_process.mjs';
import {findEventsByType} from './scenario_helpers.mjs';

const agent = 'agent-runtime';
const workflows = 'workflows';
const ptc = 'ptc-wasm';
const wf = prefix(workflows);
const timeoutMs = 180000;

async function row(replica, id) {
  const item = (await replica.rows()).find(p => p.id === prefix(id));
  assert.ok(item, id);
  return item;
}

async function finishLocally(primary, job, expected) {
  // pollPluginTask also waits for the frozen replica. Observe the task worker
  // and the writer separately while holding B behind the published revisions.
  const result = await waitUntil(async () => {
    const j = await primary.get(api + '/tasks/' + job.id);
    return ['done', 'failed', 'cancelled'].includes(j.status) ? j : null;
  }, {timeoutMs, intervalMs:250, label:'worker commit while replica is paused'});
  assert.equal(result.status, expected, result.error);
  return result;
}

async function whilePaused(peer, publish) {
  const child = peer.host.child;
  assert.equal(child.exitCode, null);
  const started = performance.now();
  await signalReplica(peer.host,'SIGSTOP');
  try {
    return await publish();
  } finally {
    await signalReplica(peer.host,'SIGCONT');
    console.log('Resumed Cloud replica after',Math.round(performance.now()-started),'ms');
  }
}

// Hold a real HTTP turn open on the lagging replica. The upstream has written
// one SSE delta before the pause and cannot finish until both replicas converge.
async function whileAgentStreams({host,auth,get}, mock, cutover) {
  const {session_id:id} = await host.createSession({title:'Cloud catch-up'},auth);
  const session = '/api/v1/p/' + prefix(agent) + '/sessions/' + id;
  const message = 'continue-' + id;
  const text = ['started-' + id, '-completed'];
  const from = mock.requests.length;
  const gate = Promise.withResolvers();
  const sent = [];
  let blocked = false;
  mock.enqueueTurn({
    text,
    onChunkSent: i => sent.push(i),
    beforeChunk(i) {
      if (i !== 1) return;
      blocked = true;
      return gate.promise;
    },
  });
  // Capture early transport errors even if they happen during the cutover.
  let outcome;
  const request = host.json('POST',session + '/messages',{auth,json:{message},timeoutMs})
    .then(result => { outcome = {result}; }, error => { outcome = {error}; });
  function assertHeld() {
    if (outcome?.error) throw outcome.error;
    assert.ok(!outcome,'Agent turn ended before the second chunk was released');
    assert.deepEqual(sent,[0]);
  }
  try {
    await waitUntil(() => blocked || outcome,{timeoutMs:30000,label:'first model delta on peer'});
    assertHeld();
    await cutover();
    assertHeld();
  } finally {
    gate.resolve();
    await request;
  }
  if (outcome.error) throw outcome.error;
  assert.deepEqual(sent,[0,1]);
  assert.equal(outcome.result.reason,'completed');
  assert.equal(outcome.result.final_text,text.join(''));
  const calls = mock.requests.slice(from).filter(r => r.body?.messages && JSON.stringify(r.body.messages).includes(message));
  assert.equal(calls.length,1,'the admitted turn must not be retried');
  assert.equal(calls[0].body.stream,true);
  assert.ok(JSON.stringify(calls[0].body.messages).includes(message));
  const events = await get(session + '/events');
  assert.equal(findEventsByType(events,'turn_end').length,1);
  const answers = findEventsByType(events,'assistant_message');
  assert.equal(answers.length,1);
  assert.ok(JSON.stringify(answers[0]).includes(text.join('')));
}

function coldReplica(replicas,start,synced) {
  return async function replacePeer(name) {
    const prior = replicas[1];
    await prior.host.stop({keepDirs:true});
    replicas[1] = await start(name);
    assert.notEqual(replicas[1].pid,prior.pid);
    await synced();
    assert.equal((await replicas[1].host.request('GET','/ready',{auth:replicas[1].auth})).status,200);
  };
}

export async function verifyFaults({
  kit, store, replicas, start, post, update, synced, applied, rejected, desired, version, current, next, invalid, mock,
}) {
  const [primary, peer] = replicas;
  const {host, auth} = primary;
  const graph = {kit,replicas,post,applied,rejected,synced,desired,store,writeFixture};
  await verifyProviderChanges(graph);
  await verifyAliasChanges(graph);
  await verifyCatalogTransitions(graph);
  const initial = desired(store);
  const revision = async () => (await primary.get(api)).cluster_sync.desired_revision;
  const before = await revision();
  const response = await host.request('POST', control(agent) + '/toggle', {
    auth, json:{enabled:false, cascade:false},
  });
  assert.ok(response.status >= 400 && response.status < 500, 'non-cascading disable must fail');
  assert.match(response.text, /dependency.*agistack\.workflows/);
  await rejected(await host.json('DELETE',control(agent),{auth}), /dependency.*agistack\.workflows/);
  assert.equal(await revision(), before);
  assert.deepEqual(desired(store), initial);
  for (const replica of replicas) {
    assert.equal((await row(replica, agent)).state, 'active');
    assert.equal((await row(replica, workflows)).state, 'active');
  }

  const config = preset => host.json('PUT', control(agent) + '/config', {auth,json:{config:{preset}}});
  const continuity = await workflowContinuity(replicas,mock);
  const catchUp = publish => continuity.catchUp(run=>whilePaused(peer,run),publish,synced);
  const added = await catchUp(async () => {
    const extra = current.get(prefix(ptc));
    const add = await finishLocally(primary, await post(api+'/install',{spec:extra}), 'done');
    await waitUntil(async () => (await row(primary,ptc)).state === 'active',
      {timeoutMs,intervalMs:250,label:'provider active on writer'});
    const stable = desired(store);
    const failed = await finishLocally(primary,
      await update(workflows, invalid.spec, invalid.target),'failed');
    assert.match(failed.error,/session releases must share one interface and authority/);
    assert.deepEqual(desired(store),stable);
    assert.equal(await revision(), add.target_desired_revision);
    // The peer missed both the installation and the next signed version.
    const optional = await finishLocally(primary,
      await update(ptc,next.get(prefix(ptc)),version(ptc,true)), 'done');
    assert.ok(optional.target_desired_revision > add.target_desired_revision);
    return optional.target_desired_revision;
  });

  await whileAgentStreams(peer,mock,async () => {
    await peer.get('/api/v1/p/' + wf + '/workflows');
    await catchUp(async () => {
      await config('read_only');
      const changed = await finishLocally(primary,
        await update(agent,next.get(prefix(agent)),version(agent,true)), 'done');
      assert.ok(changed.target_desired_revision > added + 1);
      return changed.target_desired_revision;
    });
    for (const replica of replicas) {
      const provider = await row(replica, agent);
      assert.equal(provider.config.preset,'read_only');
      assert.equal(provider.version,version(agent,true));
      const optional = await row(replica,ptc);
      assert.equal(optional.state,'active');
      assert.equal(optional.version,version(ptc,true));
      assert.equal((await row(replica,workflows)).state,'active');
      await replica.get('/api/v1/p/' + wf + '/workflows');
    }
  });
  const release = await primary.view(agent);
  await continuity.rollback(
    () => post(control(agent)+'/rollback/'+release.revision),
    async task => {
      await applied(task,'restore agent after lag');
      return (await primary.get(api+'/tasks/'+task.id)).target_desired_revision;
    },
  );
  const restored = desired(store);
  await coldReplica(replicas,start,synced)('after-catch-up-rollback');
  assert.deepEqual(desired(store),restored);
  for (const id of [agent,ptc]) {
    const view = await replicas[1].view(id);
    const record = restored[prefix(id)];
    assert.deepEqual([Number(view.revision),view.artifact,view.previous_artifact],
      [record[1],record[7],record[8]],id);
    assert.equal((await row(replicas[1],id)).version,version(id,id===ptc));
  }
  await continuity.finish();
  await config('workspace_write');
  await synced();
  await applied(await host.json('DELETE',control(ptc),{auth}),'remove optional dependency');
  assert.deepEqual(desired(store)[wf], initial[wf]);
  assert.equal(desired(store)[prefix(agent)][3], initial[prefix(agent)][3]);
  console.log('Cloud rejected invalid releases and caught up across config and version changes');
}

// Historical states cannot be created through the corrected control plane.
// Scope writes to a new test project under a revision lock. Neither production
// code nor production SQL migrations contain any fault-injection switch.
function writeFixture(store, revision, sql) {
  assert.equal(store.DATABASE_URL, process.env.TEST_DATABASE_URL);
  const url = new URL(store.DATABASE_URL);
  const project = store.AGISTACK_PG_PROJECT_ID;
  assert.match(project,/^plan-[a-zA-Z0-9_-]+$/);
  assert.ok(Number.isSafeInteger(revision) && revision > 0);
  const where = "project_id='" + project + "' AND profile_name='cloud'";
  const result = execFileSync('psql',['-XAtq','-v','ON_ERROR_STOP=1'],{
    input:`BEGIN;
      SELECT desired_revision FROM plugin_cluster_head WHERE ${where} FOR UPDATE;
      DO $$ BEGIN
        IF NOT EXISTS(SELECT 1 FROM plugin_cluster_head WHERE ${where} AND desired_revision=${revision})
          THEN RAISE EXCEPTION 'unexpected test head'; END IF;
        ${sql(where)}
      END $$;
      UPDATE plugin_cluster_head SET desired_revision=desired_revision+1 WHERE ${where}
        RETURNING desired_revision;
      COMMIT;`,
    env:{...process.env,PGUSER:decodeURIComponent(url.username),PGPASSWORD:decodeURIComponent(url.password),
      PGHOST:url.hostname,PGPORT:url.port,PGDATABASE:url.pathname.slice(1)},
    stdio:['pipe','pipe','pipe'],
  });
  assert.deepEqual(String(result).trim().split(/\s+/).map(Number),[revision,revision+1]);
  return revision+1;
}

export async function verifyRecovery({
  store, replicas, start, synced, applied, desired, install, version, current, old, invalid, checkCold,
}) {
  // The entire normal matrix has already run with the very same two PIDs.
  const primary = replicas[0];
  const {host,auth} = primary;
  const revision = async () => (await primary.get(api)).cluster_sync.desired_revision;
  const replacePeer = coldReplica(replicas,start,synced);
  const restored = desired(store);
  await replacePeer('after-rollback');
  assert.deepEqual(desired(store),restored);
  const fresh = replicas[1];
  const rows = await fresh.rows();
  for (const [key,record] of Object.entries(restored)) {
    const active = rows.find(p=>p.id===key);
    assert.equal(active?.state,'active',key);
    assert.equal(active.version,record[2],key);
    const view = await fresh.view(key.slice('agistack.'.length));
    assert.equal(Number(view.revision),record[1],key);
    assert.deepEqual([view.artifact,view.previous_artifact],record.slice(7),key);
  }
  await checkCold(fresh);
  console.log('Cloud reconstructed every rollback slot on a fresh replica');

  // A fresh installation of the stricter contract is valid with PTC present.
  // Recreate the old writer's poisoned rollback pair using the two real signed
  // archives already in this project's object store.
  await applied(await host.json('DELETE',control(workflows),{auth}),'remove workflows for legacy fixture');
  await install(invalid.spec);
  const original = restored[wf];
  assert.equal(original[3],digest(current.get(wf)));
  assert.match(original[3],/^[a-f0-9]{64}$/);
  assert.match(original[7],/^[a-f0-9]{64}$/);
  assert.match(original[2],/^\d+\.\d+\.\d+$/);
  // Hold an actual durable artifact through an old writer's incompatible
  // rollback. A replica must not omit the previous policy while it is pinned.
  const {session_id} = await host.createSession({title:'Retained before repair'},auth);
  const workflowsPath = '/api/v1/p/'+wf+'/workflows';
  const post = (url,json) => host.json('POST',url,{auth,json});
  const definition = await post(workflowsPath,{name:'Retained',steps:[
    {kind:'approval_gate',id:'confirm',prompt:'Continue?'},
  ]});
  const runPath = workflowsPath+'/'+definition.id+'/run';
  const pending = await post(runPath,{session_id});
  assert.equal(pending.status,'awaiting_approval');
  const poison = async () => writeFixture(store,await revision(), where => `
    UPDATE plugin_desired_packages SET
      previous_archive_sha256=current_archive_sha256,previous_dir_sha256=current_dir_sha256,
      previous_version=current_version,current_archive_sha256='${original[3]}',
      current_dir_sha256='${original[7]}',current_version='${original[2]}',
      parallel_revision=parallel_revision+1 WHERE ${where} AND plugin_id='${wf}';
    IF NOT FOUND THEN RAISE EXCEPTION 'missing test release'; END IF;`);
  const blocked = await poison();
  await waitUntil(async () => {
    const {cluster_sync:cluster} = await primary.get(api);
    const rows = cluster.replicas;
    if (rows.length!==2 || !rows.every(r=>r.applied_revision<blocked &&
        r.last_error?.includes('parallel_slots_busy'))) {
      throw new Error(JSON.stringify(rows.map(r=>[r.applied_revision,r.last_error])));
    }
    return true;
  },{timeoutMs,intervalMs:250,label:'both replicas protecting the pinned predecessor'});
  assert.equal(await revision(),blocked);
  // Restore the writer's actual selection, drain the gate, then replay the
  // very same historical pair. The immutable predecessor remains recoverable.
  const usable = writeFixture(store,blocked,where=>`
    UPDATE plugin_desired_packages SET
      current_archive_sha256=previous_archive_sha256,current_dir_sha256=previous_dir_sha256,
      current_version=previous_version,previous_archive_sha256=NULL,previous_dir_sha256=NULL,
      previous_version=NULL,parallel_revision=parallel_revision+1 WHERE ${where} AND plugin_id='${wf}';
    IF NOT FOUND THEN RAISE EXCEPTION 'missing pinned test release'; END IF;`);
  await synced(usable);
  const completed = await post(runPath,{session_id,decision:{
    run_id:pending.run_id,approval_call_id:JSON.parse(pending.steps[0].output).approval_call_id,
    approve:true,
  }});
  assert.equal(completed.status,'completed');
  await synced(await poison());
  assert.equal(desired(store)[wf][4],invalid.target);
  await replacePeer('legacy-slot');
  for (const replica of replicas) {
    assert.equal((await row(replica,workflows)).version,version(workflows,false));
    await replica.get('/api/v1/p/'+wf+'/workflows');
  }
  console.log('Cloud recovered signed legacy rollback with incompatible dormant predecessor');

  await install(old);
  // A different historical writer left both independently installed children
  // underneath the parent. Preserve their slots, grants and ownership through
  // recovery. Installing the parent explicitly is the only adoption step.
  const outer = prefix(envelope);
  const before = desired(store);
  const mixed = writeFixture(store,await revision(),where=>`
    UPDATE plugin_desired_packages SET source='local:legacy/'||plugin_id
      WHERE ${where} AND source='component:${outer}';
    IF NOT FOUND THEN RAISE EXCEPTION 'missing managed releases'; END IF;`);
  await replacePeer('legacy-independent');
  await synced(mixed+1);
  const independent = desired(store);
  assert.equal(await revision(),mixed+1);
  assert.equal(independent[outer][6],'detached:legacy:'+before[outer][6]);
  for (const id of children) {
    const key = prefix(id);
    const saved = [...before[key]];
    saved[6] = 'local:legacy/'+key;
    assert.deepEqual(independent[key],saved);
    for (const replica of replicas) {
      const member = await row(replica,id);
      assert.equal(member.enabled,true);
      assert.equal(member.can_uninstall,true);
      assert.equal(member.source,saved[6]);
    }
  }
  // Uninstalling the last independent member must not resurrect either
  // package, including on an old writer that did not record the detachment.
  for (const id of children) {
    await applied(await host.json('DELETE',control(id),{auth}),'retire '+id);
  }
  const inventory = async () => (await primary.get(api+'/retirements'))
    .filter(r=>children.map(prefix).includes(r.plugin_id))
    .map(r=>[r.plugin_id,r.generation,r.state]).sort();
  const retired = await inventory();
  assert.deepEqual(retired.map(([id,,state])=>[id,state]),children.map(id=>[prefix(id),'retained']));
  const retained = writeFixture(store,await revision(),where=>`
    UPDATE plugin_desired_packages SET source='local:legacy/retained'
      WHERE ${where} AND plugin_id='${outer}';
    IF NOT FOUND THEN RAISE EXCEPTION 'missing detached envelope'; END IF;`);
  await synced(retained+1);
  assert.deepEqual(await inventory(),retired);
  assert.equal(desired(store)[outer][6],'detached:legacy:local:legacy/retained');
  for (const id of children) assert.equal(desired(store)[prefix(id)],undefined);
  // Reinstall one member standalone. Adoption of that member and reclaim of
  // the other must both require the explicit, signed parent installation.
  await install(current.get(wf));
  assert.notEqual(desired(store)[wf][6],'component:'+outer);
  await install(old);
  for (const id of children) assert.equal(desired(store)[prefix(id)][6],'component:'+outer);
  assert.deepEqual(await inventory(),[]);
  console.log('Cloud preserved mixed historical installations and adopted only on explicit install');
  const parent = desired(store)[outer];
  const rev = await revision();
  await Promise.all(replicas.map(r=>r.host.stop({keepDirs:true})));
  const legacy = writeFixture(store,rev,where => `
    DELETE FROM plugin_desired_rows WHERE ${where} AND plugin_id IN ('${wf}','agistack.orchestration');
    DELETE FROM plugin_desired_packages WHERE ${where} AND source='component:agistack.automations';`);
  for (const id of children) assert.equal(desired(store)[prefix(id)],undefined);
  replicas[0] = await start('legacy-envelope-first');
  replicas[1] = await start('legacy-envelope-second');
  // Both empty data directories require a full Wasm compilation and
  // object-store restore on one runner. Allocate one cold start per process.
  await synced(legacy+1,replicas.length * timeoutMs);
  const repaired = desired(store);
  assert.deepEqual(repaired[prefix(envelope)],parent);
  for (const replica of replicas) {
    assert.equal((await replica.get(api)).cluster_sync.desired_revision,legacy+1);
    assert.equal((await replica.host.request('GET','/ready',{auth:replica.auth})).status,200);
    assert.equal((await row(replica,agent)).state,'active');
    for (const id of children) {
      const key = prefix(id);
      assert.equal(repaired[key][6],'component:'+prefix(envelope));
      assert.equal(repaired[key][3],digest(current.get(key)));
      assert.equal((await row(replica,id)).enabled,false);
    }
  }
  console.log('Cloud upgraded a signed parent-only legacy project in one revision');
}
