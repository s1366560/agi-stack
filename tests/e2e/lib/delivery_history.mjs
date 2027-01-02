// Let a real historical writer create both shapes via its HTTP API. These
// cases must keep working even when the direct database fixtures change.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {copyFileSync,mkdirSync} from 'node:fs';
import {dirname,join} from 'node:path';
import {buildAutomationRelease} from './automation_release.mjs';
import {api, children, digest, envelope, prefix} from './delivery_catalog.mjs';
import {waitUntil} from './env.mjs';
import {pgFixture} from './plan_pg.mjs';

const timeoutMs=180000;
const parent=prefix(envelope);
const agent=prefix('agent-runtime');

export async function upgradeHistoricalProjects({start,kit,store,desired}) {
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
  for (const mixed of [false,true]) {
    const name=mixed?'mixed':'parent-only';
    const project={...store,...pgFixture(),DATABASE_URL:store.DATABASE_URL};
    const writer=await start('legacy-'+name,project,binary);
    let revision;
    try {
      await kit.install(writer.host,[],writer.auth);
      const files=[current.get(agent)];
      if (mixed) files.push(...[...children].reverse().map(id=>current.get(prefix(id))));
      for (const spec of [...files,old]) {
        const task=await writer.host.json('POST',api+'/install',{auth:writer.auth,json:{spec}});
        const done=await writer.host.pollPluginTask(task.id,{auth:writer.auth,timeoutMs});
        assert.equal(done.status,'done',done.error);
      }
      assert.equal((await writer.host.request('GET','/ready',{auth:writer.auth})).status,200);
      revision=(await writer.get(api)).cluster_sync.desired_revision;
    } finally {
      await writer.host.stop({keepDirs:true});
    }
    const before=desired(project);
    assert.deepEqual(Object.keys(before).sort(),[agent,parent,...(mixed?children.map(prefix):[])].sort());
    assert.equal(before[parent][3],digest(old));
    if (mixed) for (const id of children) assert.match(before[prefix(id)][6],/^local:/);
    const readers=[];
    try {
      for (const index of [1,2]) readers.push(await start('migrate-'+name+'-'+index,project));
      await waitUntil(async()=>{
        for (const reader of readers) {
          const {cluster_sync:sync}=await reader.get(api);
          if (sync.status!=='synced' || sync.active_replicas!==2 || sync.synced_replicas!==2 ||
              sync.desired_revision!==revision+1 ||
              (await reader.host.request('GET','/ready',{auth:reader.auth})).status!==200) return false;
        }
        return true;
      },{timeoutMs,label:'historical writer migration '+name});
      const after=desired(project);
      assert.deepEqual(after[agent],before[agent]);
      assert.equal(after[parent][3],before[parent][3]);
      if (mixed) assert.equal(after[parent][6],'detached:legacy:'+before[parent][6]);
      for (const id of children.map(prefix)) {
        if (mixed) assert.deepEqual(after[id],before[id]);
        else assert.equal(after[id][6],'component:'+parent);
        assert.equal(after[id][3],digest(current.get(id)));
        for (const reader of readers) {
          const member=(await reader.rows()).find(row=>row.id===id);
          assert.equal(member.source,after[id][6]);
          assert.equal(member.enabled,mixed);
          if (mixed) {
            assert.equal(member.state,'active');
            assert.equal(member.can_uninstall,true);
          }
        }
      }
      if (mixed) for (const reader of readers) await reader.get('/api/v1/p/agistack.workflows/workflows');
      console.log('Migrated historical Cloud project',name,revision,'to',revision+1);
    } finally {
      await Promise.all(readers.map(({host})=>host.stop({keepDirs:true})));
    }
  }
}
