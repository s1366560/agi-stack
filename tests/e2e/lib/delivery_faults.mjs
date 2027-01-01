// Exercise failed desired-state writes, missed revisions and old Cloud layouts
// in the disposable project created by plugin_cloud_delivery.mjs.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {setTimeout as delay} from 'node:timers/promises';
import {api, children, control, digest, envelope, prefix} from './delivery_catalog.mjs';
import {waitUntil} from './env.mjs';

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

export async function verifyFaults({
  store, replicas, post, update, synced, applied, rejected, desired, version, current, next, invalid,
}) {
  const [primary, peer] = replicas;
  const {host, auth} = primary;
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
  let target;
  const processB = peer.host.child;
  assert.equal(processB.exitCode, null);
  assert.ok(processB.kill('SIGSTOP'));
  try {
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

    await config('read_only');
    const changed = await finishLocally(primary,
      await update(agent,next.get(prefix(agent)),version(agent,true)), 'done');
    target = changed.target_desired_revision;
    assert.ok(target > add.target_desired_revision + 1);
  } finally {
    processB.kill('SIGCONT');
  }
  // Exercise the real consumer route throughout catch-up. The matching Rust
  // test also holds an admitted call and checks both activation identities.
  let converged = false;
  const sync = synced(target).finally(() => { converged = true; });
  async function readWhileCatchingUp() {
    do {
      await peer.get('/api/v1/p/' + wf + '/workflows');
      await delay(150);
    } while (!converged);
  }
  await Promise.all([sync,readWhileCatchingUp()]);
  for (const replica of replicas) {
    const provider = await row(replica, agent);
    assert.equal(provider.config.preset,'read_only');
    assert.equal(provider.version,version(agent,true));
    assert.equal((await row(replica,ptc)).state,'active');
    assert.equal((await row(replica,workflows)).state,'active');
    await replica.get('/api/v1/p/' + wf + '/workflows');
  }
  const release = await primary.view(agent);
  await applied(await post(control(agent)+'/rollback/'+release.revision),'restore agent after lag');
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
  async function replacePeer(name) {
    const prior = replicas[1];
    await prior.host.stop({keepDirs:true});
    replicas[1] = await start(name);
    assert.notEqual(replicas[1].pid,prior.pid);
    await synced();
    assert.equal((await replicas[1].host.request('GET','/ready',{auth:replicas[1].auth})).status,200);
  }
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
  const poisoned = writeFixture(store,await revision(), where => `
    UPDATE plugin_desired_packages SET
      previous_archive_sha256=current_archive_sha256,previous_dir_sha256=current_dir_sha256,
      previous_version=current_version,current_archive_sha256='${original[3]}',
      current_dir_sha256='${original[7]}',current_version='${original[2]}',
      parallel_revision=parallel_revision+1 WHERE ${where} AND plugin_id='${wf}';
    IF NOT FOUND THEN RAISE EXCEPTION 'missing test release'; END IF;`);
  await synced(poisoned);
  assert.equal(desired(store)[wf][4],invalid.target);
  await replacePeer('legacy-slot');
  for (const replica of replicas) {
    assert.equal((await row(replica,workflows)).version,version(workflows,false));
    await replica.get('/api/v1/p/'+wf+'/workflows');
  }
  console.log('Cloud recovered signed legacy rollback with incompatible dormant predecessor');

  await install(old);
  const parent = desired(store)[prefix(envelope)];
  const rev = await revision();
  await Promise.all(replicas.map(r=>r.host.stop({keepDirs:true})));
  const legacy = writeFixture(store,rev,where => `
    DELETE FROM plugin_desired_rows WHERE ${where} AND plugin_id IN ('${wf}','agistack.orchestration');
    DELETE FROM plugin_desired_packages WHERE ${where} AND source='component:agistack.automations';`);
  for (const id of children) assert.equal(desired(store)[prefix(id)],undefined);
  replicas[0] = await start('legacy-envelope-first');
  replicas[1] = await start('legacy-envelope-second');
  await synced(legacy+1);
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
