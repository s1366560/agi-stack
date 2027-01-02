// A real historical writer creates these projects over HTTP. Every reader
// starts with an empty data directory and the same shared storage.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {copyFileSync,mkdirSync} from 'node:fs';
import {dirname,join} from 'node:path';
import {buildAutomationRelease} from './automation_release.mjs';
import {api, children, digest, envelope, prefix} from './delivery_catalog.mjs';
import {waitUntil} from './env.mjs';
import {pgFixture} from './plan_pg.mjs';
import {packageVersion} from './signed_packages.mjs';

const timeoutMs=180000;
const parent=prefix(envelope);
const agent=prefix('agent-runtime');
const workflows=prefix('workflows');
const orchestration=prefix('orchestration');
const workflowApi='/api/v1/p/'+workflows;

export function verifyHistoricalSelection(before,after,rows) {
  assert.deepEqual(after[agent],before[agent]);
  assert.equal(after[parent][3],before[parent][3]);
  const detached=children.some(name=>before[prefix(name)]);
  if (detached) assert.equal(after[parent][6],'detached:legacy:'+before[parent][6]);
  for (const id of children.map(prefix)) {
    const member=rows.find(row=>row.id===id);
    if (detached && !before[id]) {
      assert.equal(after[id],undefined,id+' unexpectedly adopted');
      assert.equal(member,undefined,id+' unexpectedly mounted');
      continue;
    }
    if (detached) {
      assert.deepEqual(after[id],before[id],id);
      assert.equal(member?.state,'active',id);
      assert.equal(member.can_uninstall,true,id);
    } else {
      assert.equal(after[id][6],'component:'+parent);
    }
    assert.equal(member.source,after[id][6],id);
    assert.equal(member.version,after[id][2],id);
    assert.equal(member.enabled,detached,id);
  }
}

// Leave a real approval open on the old writer. The session, checkpoint,
// artifact and decision identity must survive the transition to a new host.
async function pendingApproval({host,auth}) {
  const {session_id}=await host.createSession({title:'Historical approval'},auth);
  const definition=await host.json('POST',workflowApi+'/workflows',{auth,json:{
    name:'Retained decision',steps:[{kind:'approval_gate',id:'confirm',prompt:'Continue?'}],
  }});
  const path=workflowApi+'/workflows/'+definition.id+'/run';
  const pending=await host.json('POST',path,{auth,json:{session_id}});
  assert.equal(pending.status,'awaiting_approval');
  const {approval_call_id}=JSON.parse(pending.steps[0].output);
  assert.ok(approval_call_id);
  return async readers=>{
    const read=reader=>reader.get(workflowApi+'/runs?session_id='+encodeURIComponent(session_id));
    for (const reader of readers) assert.deepEqual(await read(reader),[pending]);
    const [first]=readers;
    const done=await first.host.json('POST',path,{auth:first.auth,json:{
      session_id,decision:{run_id:pending.run_id,approval_call_id,approve:true},
    }});
    assert.equal(done.status,'completed');
    assert.equal(done.run_id,pending.run_id);
    for (const reader of readers) assert.deepEqual(await read(reader),[done]);
  };
}

export async function upgradeHistoricalProjects({start,kit,store,desired,next}) {
  const binary=process.env.AGISTACK_HISTORY_WRITER;
  if (process.env.AGISTACK_DELIVERY_BUILD==='release') assert.ok(binary,'missing historical writer');
  if (!binary) return;
  const source=dirname(binary);
  const dir=join(kit.stage,'history');
  mkdirSync(dir);
  const cli=(...args)=>execFileSync(join(source,'agistack-plugin'),args,{stdio:'pipe',timeout:timeoutMs});
  const current=new Map();
  for (const [name,version] of [['agent-runtime','0.7.0'],['workflows','0.8.0'],['orchestration','0.6.1']]) {
    const file=prefix(name)+'-'+version+'.agipkg';
    const path=join(dir,file);
    copyFileSync(join(source,file),path);
    cli('sign',path,'--key',join(kit.stage,'publisher.key'));
    cli('verify',path,'--trusted-keys',join(kit.stage,'trusted.json'));
    current.set(prefix(name),path);
  }
  const old=buildAutomationRelease({cli,stage:kit.stage},current,dir,'0.1.2');
  const newer=next.get(orchestration);
  cli('verify',newer,'--trusted-keys',join(kit.stage,'trusted.json'));
  assert.notEqual(packageVersion(newer),packageVersion(current.get(orchestration)));
  const single=[[workflows,current.get(workflows)]];
  for (const [name,standalone] of [
    ['parent-only',[]],
    ['mixed',[[orchestration,current.get(orchestration)],...single]],
    ['single',single],
    ['mismatched',[[orchestration,newer],...single]],
  ]) {
    const project={...store,...pgFixture(),DATABASE_URL:store.DATABASE_URL};
    const writer=await start('legacy-'+name,project,binary);
    let revision;
    let resume;
    try {
      await kit.install(writer.host,[],writer.auth);
      const files=[current.get(agent),...standalone.map(([,file])=>file),old];
      for (const spec of files) {
        const task=await writer.host.json('POST',api+'/install',{auth:writer.auth,json:{spec}});
        const done=await writer.host.pollPluginTask(task.id,{auth:writer.auth,timeoutMs});
        assert.equal(done.status,'done',done.error);
      }
      assert.equal((await writer.host.request('GET','/ready',{auth:writer.auth})).status,200);
      if (name==='single') resume=await pendingApproval(writer);
      revision=(await writer.get(api)).cluster_sync.desired_revision;
    } finally {
      await writer.host.stop({keepDirs:true});
    }
    const before=desired(project);
    assert.deepEqual(Object.keys(before).sort(),[agent,parent,...standalone.map(([id])=>id)].sort());
    assert.equal(before[parent][3],digest(old));
    for (const [id,file] of standalone) {
      assert.match(before[id][6],/^local:/);
      assert.equal(before[id][2],packageVersion(file));
      assert.equal(before[id][3],digest(file));
    }
    const readers=[];
    try {
      for (const index of [1,2]) readers.push(await start('migrate-'+name+'-'+index,project));
      await waitUntil(async()=>{
        for (const reader of readers) {
          const {cluster_sync:sync}=await reader.get(api);
          if (sync.status!=='synced' || sync.active_replicas!==2 || sync.synced_replicas!==2 ||
              sync.desired_revision!==revision+1 || sync.replicas.length!==2 ||
              !sync.replicas.every(r=>r.applied_revision===revision+1)) {
            const state=sync.replicas.map(r=>[r.replica_id,r.sync_phase,r.applied_revision,r.last_error]);
            throw new Error(JSON.stringify({target:revision+1,desired:sync.desired_revision,state}));
          }
          if ((await reader.host.request('GET','/ready',{auth:reader.auth})).status!==200) return false;
        }
        return true;
      },{timeoutMs,label:'historical writer migration '+name});
      const after=desired(project);
      if (!standalone.length) {
        for (const id of children.map(prefix)) assert.equal(after[id][3],digest(current.get(id)));
      }
      for (const reader of readers) {
        verifyHistoricalSelection(before,after,await reader.rows());
        if (before[workflows]) await reader.get(workflowApi+'/workflows');
      }
      if (resume) await resume(readers);
      console.log('Migrated historical Cloud project',name,revision,'to',revision+1);
    } finally {
      await Promise.all(readers.map(({host})=>host.stop({keepDirs:true})));
    }
  }
}
