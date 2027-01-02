// Both dynamic replicas use the same PostgreSQL project and object store.
// Neither replica is restarted between releases. Inspect both local runtimes
// as well as the publication that the task worker committed.
import assert from 'node:assert/strict';
import {clientArgs} from './lib/delivery_client.mjs';
import {execFileSync,spawn} from 'node:child_process';
import {mkdirSync, readFileSync, rmSync, writeFileSync} from 'node:fs';
import {basename, join} from 'node:path';
import {gzipSync, gunzipSync} from 'node:zlib';
import {buildAutomationRelease} from './lib/automation_release.mjs';
import test from 'node:test';
import {randomSecret, waitUntil} from './lib/env.mjs';
import {releaseTimeout} from './lib/signed_packages.mjs';
import {pgFixture, fixtureAdminPassword} from './lib/plan_pg.mjs';
import {startCloudWithSuperadmin} from './lib/scenario_helpers.mjs';
import {upgradeHistoricalProjects} from './lib/delivery_history.mjs';
import {imageOptions,servingPid} from './lib/delivery_process.mjs';
import {brokenVersion, descriptor, packRelease, patchVersion} from './lib/delivery_patch.mjs';
import {fixtureSource, writeFixtureManifest} from './lib/packaged_fixture.mjs';
import {
  api, children, control, digest, envelope, livePeers, prefix, probeRelease, publishCatalog,
} from './lib/delivery_catalog.mjs';

import {connectDeliveryMarket} from './lib/delivery_remote.mjs';
import {exerciseBusiness,exerciseUpdate,fixtureModel,fixtureWorkspace,evaluationService} from './lib/delivery_business.mjs';
import {verifyFaults,verifyRecovery} from './lib/delivery_faults.mjs';

const timeoutMs = 180000;
const managed = 'component:' + prefix(envelope);
const version = (id, patched) => {
  const base = descriptor(id).version;
  return patched ? patchVersion(base) : base;
};

function desired(store) {
  const url = new URL(store.DATABASE_URL);
  const project = store.AGISTACK_PG_PROJECT_ID;
  assert.match(project, /^plan-[a-zA-Z0-9_-]+$/);
  const sql = `SELECT COALESCE(json_object_agg(plugin_id, json_build_array(
    installation_id, parallel_revision, current_version, current_archive_sha256,
    previous_version, previous_archive_sha256, source, current_dir_sha256, previous_dir_sha256)), '{}')
    FROM plugin_desired_packages WHERE project_id='${project}' AND profile_name='cloud'`;
  return JSON.parse(execFileSync('psql', ['-XAt', '-v', 'ON_ERROR_STOP=1', '-c', sql], {
    env:{...process.env,PGUSER:decodeURIComponent(url.username),PGPASSWORD:decodeURIComponent(url.password),
      PGHOST:url.hostname,PGPORT:url.port,PGDATABASE:url.pathname.slice(1)},
    stdio:['ignore','pipe','pipe'],
  }));
}

function incompatibleConsumer(kit) {
  const {dir,manifest,read} = fixtureSource(kit.stage,'workflows','required-ptc');
  const v = patchVersion(version('workflows',true));
  const source = read(manifest).replace(/^version = ".*"$/m, 'version = "' + v + '"')
    .replace('target = "capability:ptc-wasm"\noptional = true',
      'target = "capability:ptc-wasm"\noptional = false');
  assert.ok(source.includes('target = "capability:ptc-wasm"\noptional = false'));
  writeFixtureManifest(dir,source);
  return {spec:kit.pack('workflows',dir),target:v};
}

// A different compressor can preserve the entire signed payload yet change
// the archive selected by its parent. A no-op must preserve the exact bytes.
function repackedComponent(kit, current) {
  const dir = join(kit.stage, 'repacked');
  mkdirSync(dir);
  const child = prefix('orchestration');
  const original = current.get(child);
  const repacked = join(dir, basename(original));
  const bytes = gzipSync(gunzipSync(readFileSync(original)), {level:1});
  bytes[9] = 255; // agipkg requires the platform-neutral gzip OS field.
  writeFileSync(repacked,bytes);
  assert.notEqual(digest(repacked),digest(original));
  kit.cli('verify',repacked,'--trusted-keys',join(kit.stage,'trusted.json'));
  const releases = new Map(current);
  releases.set(child,repacked);
  const target = patchVersion(version(envelope,true));
  return {spec:buildAutomationRelease(kit,releases,dir,target),target};
}

test('signed catalog releases converge on two fixed dynamic Cloud replicas', {
  timeout:releaseTimeout(7200000,53),
}, async t => {
  const {kit,lifecycle,binary,frozen,order,current,next,old,patch,siblingPatch,broken,brokenEnvelope,regressions} = publishCatalog(t,'cloud');
  const invalid = incompatibleConsumer(kit);
  Object.assign(kit.options.env,await evaluationService(lifecycle));
  const cube=await fixtureWorkspace(lifecycle);
  const store = {...pgFixture(),AGISTACK_REQUIRE_SHARED_VAULT:'1',AGISTACK_VAULT_MASTER_KEY:randomSecret(32)};
  const adminPassword = fixtureAdminPassword(store);
  const secretKey = randomSecret(32);
  async function start(name,project=store,writer) {
    const dataDir=join(kit.stage,name);
    mkdirSync(dataDir);
    const {host,adminAuth:auth,adminEmail} = await startCloudWithSuperadmin(lifecycle,{adminPassword,hostOpts:{
      ...(writer ? {spawnHost:(spec,{workspaceDir})=>spawn(writer,spec.args,{
        cwd:workspaceDir,env:spec.env,stdio:['ignore','pipe','pipe'],
      })} : imageOptions(kit.stage)),
      extraArgs:clientArgs(),dataDir,workspaceDir:kit.options.workspaceDir,skipDefaultPlugins:true,secretKey,
      env:{...kit.options.env,...project,AGISTACK_STORAGE_BACKEND:'postgres',
        AGISTACK_PLUGIN_MANAGEMENT_MODE:'dynamic',AGISTACK_PLUGIN_SYNC_PERIODIC_SECS:'3',POD_NAME:name},
    }});
    const get = path => host.json('GET',path,{auth});
    return {host,auth,adminEmail,adminPassword,cube,pid:host.child.pid,get,rows:async ()=>(await get(api)).plugins,
      view:id=>get(control(id)+'/release')};
  }
  // A retained namespace is created only after the last owner across
  // *all* projects in one database uninstalls. CI provisions an independent
  // database. Local runs with a single disposable DB create the other owners
  // after the retirement checks, leaving the same assertions in force.
  const historyDb=process.env.TEST_HISTORY_DATABASE_URL;
  if (historyDb) {
    assert.notEqual(historyDb,store.DATABASE_URL);
    await upgradeHistoricalProjects({start,kit,next,store:{...store,DATABASE_URL:historyDb},desired});
  }
  const primary = await start('delivery-first');
  const peer = await start('delivery-second');
  const replicas = [primary,peer];
  const {host,auth} = primary;
  assert.notEqual(primary.pid,peer.pid);
  await kit.install(host,[],auth);
  const post = (path,json) => host.json('POST',path,{auth,json});
  async function synced(target=0,budgetMs=timeoutMs) {
    await waitUntil(async()=>{
      for (const replica of replicas) {
        assert.equal(replica.host.child.pid,replica.pid);
        assert.equal(replica.host.child.exitCode,null);
        const {cluster_sync:sync} = await replica.get(api);
        if (sync.status!=='synced' || sync.active_replicas!==2 || sync.synced_replicas!==2 ||
            sync.desired_revision<target || sync.replicas.length!==2 ||
            !sync.replicas.every(r=>r.applied_revision===sync.desired_revision)) {
          // waitUntil retains the last mismatch for the timeout report.
          const states = sync.replicas.map(r=>[r.replica_id,r.sync_phase,r.applied_revision,r.last_error]);
          throw new Error(JSON.stringify({desired:sync.desired_revision,status:sync.status,states}));
        }
      }
      return true;
    }, {timeoutMs:budgetMs,intervalMs:250,label:'both live replicas serving revision '+target});
  }
  await synced();
  const remote = await connectDeliveryMarket(kit,lifecycle,replicas,synced);
  async function applied(job,label) {
    const done = await host.pollPluginTask(job.id,{auth,timeoutMs});
    assert.equal(done.status,'done',label+' '+done.error);
    assert.ok(done.target_desired_revision>0,label);
    await synced(done.target_desired_revision);
  }
  async function rejected(job,reason) {
    const done=await host.pollPluginTask(job.id,{auth,timeoutMs});
    assert.equal(done.status,'failed',JSON.stringify([done.status,done.error]));
    assert.match(done.error,reason);
    await synced();
  }
  const install = async spec => applied(await remote.install(spec),spec);
  const remove = async id => applied(await host.json('DELETE',control(id),{auth}),id);
  async function update(id,spec,target) {
    const preview = await post(api+'/inspect',{spec});
    assert.equal(preview.trusted,true,id);
    assert.ok(preview.package_sha256,id);
    return post(control(id)+'/update',{local_spec:spec,target_version:target,
      expected_sha256:preview.package_sha256,approved_review:preview.update_review});
  }

  // Both reproducers must fail before publication. No desired version, previous
  // slot, release revision or running instance may be changed by either task.
  const workflows = current.get(prefix('workflows'));
  const initial = desired(store);
  // Host-local workspace and PTY mounts are never available on a Cloud pod.
  const localWorkspace = packRelease(kit,'dev-workspace',false);
  await rejected(await post(api+'/install',{spec:localWorkspace}),/ERR_CLIENT_UPGRADE_REQUIRED/);
  assert.deepEqual(desired(store),initial);
  await rejected(await post(api+'/install',{spec:workflows}),/dependency.*agent-runtime/);
  assert.deepEqual(desired(store),initial);
  await install(current.get(prefix('agent-runtime')));
  await install(old);
  async function ownership(source,enabled) {
    for (const replica of replicas) {
      const rows = await replica.rows();
      for (const id of children) {
        const row = rows.find(p=>p.id===prefix(id));
        assert.equal(row?.source,source,id);
        assert.equal(row.enabled,enabled,id);
        assert.equal(row.can_uninstall,source!==managed,id);
        assert.equal(row.version,version(id,false),id);
      }
    }
  }
  await ownership(managed,false);
  await remove(envelope);
  await ownership('local',false);
  for (const id of children) await remove(id);
  await install(workflows);
  const previous = desired(store);
  await rejected(await update('workflows',invalid.spec,invalid.target),/dependency.*ptc-wasm/);
  assert.deepEqual(desired(store),previous);
  for (const replica of replicas) {
    const active = (await replica.rows()).find(p=>p.id===prefix('workflows'));
    assert.equal(active.state,'active');
    assert.equal(active.version,version('workflows',false));
  }
  const scenario = {kit,store,replicas,start,post,update,synced,applied,rejected,desired,
    install:spec=>spec===invalid.spec ? appliedFromLocal(spec) : install(spec),
    version,current,next,old,patch,invalid};
  async function appliedFromLocal(spec) {
    await applied(await post(api+'/install',{spec}),spec);
  }
  await install(current.get(prefix('llm-router')));
  const mock = await fixtureModel(lifecycle,replicas);
  await verifyFaults({...scenario,mock});
  for (const replica of replicas) await remote.refresh(replica);
  const fixed = replicas.map(r=>r.pid);
  const serving = replicas.map(r=>servingPid(r.host));
  assert.notEqual(serving[0],serving[1]);
  for (const id of order) {
    if (!['agent-runtime','workflows','llm-router'].includes(id)) await install(current.get(prefix(id)));
  }
  const grants = new Map((await primary.rows()).map(p=>[p.id,[...p.permissions_granted].sort()]));
  const {session_id} = await host.createSession({title:'Cloud release continuity'},auth);
  const sourceFor = (id,patched) => id===envelope ? (patched?patch:old) : (patched?next:current).get(prefix(id));

  // Leave the two serving replicas running. Boot a temporary reader with a
  // clean artifact store at this exact desired revision, before any other write.
  async function recover(id,subject,runs,restored,expected) {
    const fresh = await start('rollback-reader');
    try {
      assert.ok(!fixed.includes(fresh.pid));
      await waitUntil(async ()=>(await fresh.host.request('GET','/ready',{auth:fresh.auth})).status===200,
        {timeoutMs,label:'rollback reader ready '+id});
      assert.deepEqual(desired(store),restored);
      const rows=await fresh.rows();
      for (const name of id===envelope ? [envelope,...children] : [id]) {
        const key=prefix(name);
        const record=restored[key];
        const view=await fresh.view(name);
        assert.deepEqual([Number(view.revision),view.artifact,view.previous_artifact],
          [record[1],record[7],record[8]],key);
        assert.equal(rows.find(r=>r.id===key)?.version,record[2],key);
        if (id===envelope && name!==id) assert.equal(rows.find(r=>r.id===key)?.source,managed);
      }
      const row=rows.find(r=>r.id===prefix(subject));
      assert.equal(await probeRelease(fresh.host,fresh.auth,row,subject,false,grants,session_id),expected);
      for (const run of runs) await run.restore(fresh);
      const cold=await exerciseBusiness(fresh,mock,subject,kit.options.workspaceDir);
      await cold('cold');
      assert.deepEqual(desired(store),restored);
      console.log('Cloud cold rollback',id,subject);
    } finally {
      await fresh.host.stop();
      rmSync(fresh.host.dataDir,{recursive:true,force:true});
    }
    // Wait for the reader's lease to leave the active set.
    await synced();
  }

  async function roundTrip(id, member='workflows', bundlePatch=patch, negative=false) {
    const bundle = id===envelope;
    const subject = bundle?member:id;
    const changing = [...new Set([id,subject])];
    const except = changing.map(prefix);
    const unchanged = state => Object.fromEntries(Object.entries(state).filter(([key])=>!except.includes(key)));
    const before = desired(store);
    const rows = await Promise.all(replicas.map(r=>r.rows()));
    const lives = rows.map(list=>livePeers(list,except));
    const runs = [];
    for (const replica of replicas) {
      runs.push(await exerciseBusiness(replica,mock,subject,kit.options.workspaceDir));
    }
    const original = await Promise.all(replicas.map((r,i)=>probeRelease(r.host,r.auth,
      rows[i].find(p=>p.id===prefix(subject)),subject,false,grants,session_id)));
    for (const run of runs) await run('original');
    async function verify(patched, prior) {
      assert.deepEqual(replicas.map(r=>servingPid(r.host)),serving);
      const state = desired(store);
      assert.deepEqual(unchanged(state),unchanged(before),'unrelated slots changed for '+id);
      for (const name of changing) {
        const key = prefix(name);
        const [installation,revision,v,sha,pv,psha] = state[key];
        assert.equal(installation,before[key][0]);
        assert.equal(revision,prior[key][1]+1,key);
        const second = name===envelope && patched && member==='orchestration';
        const target = negative && patched ? brokenVersion(name) : second ? patchVersion(version(name,true)) : version(name,patched);
        const file = negative && patched && name!==envelope ? (regressions.get(name) ?? broken) : name===envelope && patched ? bundlePatch : sourceFor(name,patched);
        assert.deepEqual([v,sha],[target,digest(file)],key);
        assert.deepEqual([pv,psha],prior[key].slice(2,4),key);
      }
      for (const [i,r] of replicas.entries()) {
        const list = await r.rows();
        assert.deepEqual(livePeers(list,except),lives[i],'unrelated runtime changed for '+id);
        for (const name of changing) {
          const release = await r.view(name);
          const row = list.find(p=>p.id===prefix(name));
          assert.equal(row.version,state[prefix(name)][2],name);
          assert.equal(row.state,'active',name);
          assert.equal(Number(release.revision),state[prefix(name)][1],name);
          assert.equal(release.previous_version,prior[prefix(name)][2],name);
          assert.notEqual(release.artifact,release.previous_artifact,name);
          assert.deepEqual([release.artifact,release.previous_artifact],state[prefix(name)].slice(7),name);
        }
        const status = await probeRelease(r.host,r.auth,list.find(p=>p.id===prefix(subject)),
          subject,patched,grants,session_id,negative && patched ? brokenVersion(subject) : undefined);
        if (!patched) assert.equal(status,original[i],id);
      }
      return state;
    }
    const job = await remote.update(bundle || negative ? bundlePatch : sourceFor(id,true));
    await applied(job,id);
    const live = await verify(true,before);
    for (const run of runs) await exerciseUpdate(run,negative,subject);
    await applied(await post(control(id)+'/rollback/'+live[prefix(id)][1]),id);
    const restored = await verify(false,live);
    for (const run of runs) await run('rollback');
    await remote.withdraw();
    await recover(id,subject,runs,restored,original[0]);
    console.log(negative?'Cloud rejected broken behavior and restored':'Cloud updated and restored',id);
  }
  for (const id of order) await roundTrip(id);
  for (const [id,file] of regressions) await roundTrip(id,id,file,true);
  await roundTrip('workflows','workflows',broken,true);
  await install(old);
  await ownership(managed,true);
  const adopted = desired(store);
  await rejected(await post(api+'/install',{spec:next.get(prefix('workflows'))}),/managed/);
  assert.deepEqual(desired(store),adopted);
  const repacked = repackedComponent(kit,current);
  await rejected(await update(envelope,repacked.spec,repacked.target),/component archive changed/);
  assert.deepEqual(desired(store),adopted);
  await roundTrip(envelope);
  await roundTrip(envelope,'orchestration',siblingPatch);
  await roundTrip(envelope,'workflows',brokenEnvelope,true);
  await remove(envelope);
  await ownership('local',true);
  for (const id of children) await roundTrip(id);
  await roundTrip('workflows','workflows',broken,true);
  for (const replica of replicas) await replica.get('/api/v1/p/agistack.agent-runtime/sessions/'+session_id+'/events');
  remote.assertDownloaded();
  assert.deepEqual(replicas.map(r=>r.pid),fixed);
  async function checkCold(fresh) {
    const rows = await fresh.rows();
    for (const id of order) {
      await probeRelease(fresh.host,fresh.auth,rows.find(p=>p.id===prefix(id)),id,false,grants,session_id);
      const run = await exerciseBusiness(fresh,mock,id,kit.options.workspaceDir);
      await run('cold');
    }
    await fresh.get('/api/v1/p/agistack.agent-runtime/sessions/'+session_id+'/events');
  }
  await verifyRecovery({...scenario,checkCold});
  if (!historyDb) await upgradeHistoricalProjects({start,kit,next,store,desired});
  assert.equal(digest(binary),frozen);
});
