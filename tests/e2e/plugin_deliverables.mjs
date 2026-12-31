// One card fits in a Wasm host request. The complete history does not.
import assert from 'node:assert/strict';
import {readFileSync,readdirSync,writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {test} from 'node:test';
import {signedPackages} from './lib/signed_packages.mjs';
import {startHost} from './lib/host_process.mjs';
import {startMockLlm} from './lib/mock_llm.mjs';
import {release} from './lib/stream_upgrade.mjs';
import {installLocalPluginAndWait,findToolResults,extractToolResultText} from './lib/scenario_helpers.mjs';

test('signed deliverables append and read more than 256 KiB after reboot',async t=>{
  const kit = signedPackages();
  let host;
  const model = await startMockLlm();
  t.after(async ()=>{await host?.stop();await model.close();kit.cleanup();});
  host = await startHost(kit.options);
  await kit.install(host,['llm-router','agent-runtime','tools-workspace']);
  const [first,next] = release(kit,'deliverables',[
    ['backend/src/guest.rs',/\n(\s+)title,\n\s+kind,/, '\n$1title: format!("[V2] {title}"),\n$1kind,'],
  ],false);
  const pid = host.child.pid;
  const install = async pkg => {
    const task = await installLocalPluginAndWait(host,pkg,{acceptRisk:false});
    assert.equal(task.status,'done',task.error);
    assert.equal(task.needs_restart,false);
    assert.equal(host.child.pid,pid);
  };
  await install(first);
  await host.configureMockLlm(model);
  const {session_id} = await host.createSession({title:'Cards'});
  const api = '/api/v1/p/agistack.';
  const agent = api+'agent-runtime/sessions/'+session_id;
  const path = api+'deliverables/sessions/'+session_id+'/deliverables';
  const original = Buffer.from([0xff,0x00,0x01,0x02,0x42]);
  const filename = 'original.bin';
  writeFileSync(join(kit.options.workspaceDir, filename), original);
  const cards = Array.from({length:6},(_,i)=>({
    id:'card-'+i,name:'present_deliverable',
    arguments:{title:'Report '+i,kind:'report',content:String(i).repeat(48*1024)},
  }));
  cards[0].arguments.path = filename;
  let initial;
  for (const [index,card] of cards.entries()) {
    if (index===3) {
      initial = await host.json('GET',path,{query:{limit:2}});
      assert.equal(initial.next_cursor,2);
      await install(next);
      assert.equal((await host.request('GET',api+'deliverables/changes')).status,503);
    }
    if (index===5) {
      const route='/api/v1/plugins/agistack.deliverables';
      const {revision}=await host.json('GET',route+'/release');
      const job=await host.json('POST',route+'/rollback/'+revision,{json:{}});
      const task=await host.pollPluginTask(job.id);
      assert.equal(task.status,'done',task.error);
      assert.equal(task.needs_restart,false);
      assert.equal(host.child.pid,pid);
    }
    model.enqueueTurns([{toolCalls:[card]},{text:'Stored'}]);
    await host.json('POST',agent+'/messages',{json:{message:'Create '+card.arguments.title}});
    const [result] = findToolResults(await host.json('GET',agent+'/events'),card.id);
    assert.equal(result?.is_error,false,result ? extractToolResultText(result).slice(0,100):card.id);
    const {items}=await host.json('GET',path,{query:{limit:1,cursor:index}});
    assert.equal(items[0].title,expectedTitle(index));
    const receipt = JSON.parse(extractToolResultText(result));
    assert.equal(receipt.id,items[0].id);
    assert.equal(receipt.session_id,session_id);
    assert.equal(receipt.content_truncated,true);
    if (index===0) {
      assert.equal(receipt.attachment?.filename,filename);
      writeFileSync(join(kit.options.workspaceDir, filename),'overwritten');
    }
  }
  await host.stop();
  const profile=join(kit.options.dataDir,'profiles','desktop');
  const patch=()=>readFileSync(join(profile,'profile.patch.yaml'));
  const versions=()=>JSON.parse(readFileSync(join(profile,'installed-versions.json')));
  const backups=()=>readdirSync(profile).filter(name=>name.endsWith('.bak')).sort();
  const userChoices=patch();
  const before=versions();
  const root='agistack.agent-runtime';
  const member='agistack.deliverables';
  assert.deepEqual(Object.keys(before.packages[root].components).sort(),[root,member]);
  assert.ok(!before.packages[member]);
  // Downgrade the storage layout, never restore an out-of-date user snapshot.
  const rollback=()=>kit.cli('migrate',kit.options.dataDir,'--profile','desktop','--rollback');
  rollback();
  const legacy=versions();
  for (const id of [root,member]) {
    const {parallel,...record}=before.packages[root].components[id];
    assert.deepEqual(legacy.packages[id],record);
    assert.deepEqual(legacy.parallel[id],parallel);
  }
  const firstBackups=backups();
  assert.ok(firstBackups.length>0);
  rollback();
  assert.deepEqual(backups(),firstBackups);
  assert.deepEqual(patch(),userChoices);
  host=await startHost(kit.options);
  assert.deepEqual(versions(),before);
  assert.deepEqual(patch(),userChoices);
  assert.deepEqual(await host.json('GET',path,{query:{limit:2}}),initial);
  const stored = [...initial.items];
  let cursor = initial.next_cursor;
  do {
    const page = await host.json('GET',path,{query:{limit:2,cursor}});
    assert.equal(page.items.length,2);
    stored.push(...page.items);
    cursor=page.next_cursor;
    if (cursor!==null) assert.equal(cursor,stored.length);
  } while(cursor!==null);
  assert.deepEqual(stored.map(item=>item.id),cards.map(card=>'call-'+card.id));
  assert.deepEqual(await host.json('GET',path,{query:{id:stored[0].id}}), stored[0]);
  assert.equal((await host.request('GET',path,{query:{id:'absent'}})).status,404);
  const newest = await host.json('GET',path,{query:{newest:true,limit:2}});
  assert.deepEqual(newest.items,stored.slice(-2).reverse());
  assert.equal(newest.next_cursor,4);
  assert.equal(newest.newest,true);
  const attachment = api+'agent-runtime/attachments/'+stored[0].attachment.id;
  const download = await host.request('GET',attachment,{query:{session_id}});
  assert.equal(download.status,200);
  assert.deepEqual(download.buffer,original);
  assert.equal((await host.request('GET',attachment,{query:{session_id:'other'}})).status,404);
  assert.equal((await host.request('GET',attachment,{query:{session_id,preview:'pdf'}})).status,415);
  for (const [index,card] of cards.entries()) {
    const item=stored.find(c=>c.title===expectedTitle(index));
    assert.equal(item?.id,'call-'+card.id);
    assert.ok(item.content===card.arguments.content);
  }
  assert.equal((await host.request('GET',path+'?cursor=100')).status,400);

  function expectedTitle(index) {
    return (index===3 || index===4 ? '[V2] ' : '') + cards[index].arguments.title;
  }
});
