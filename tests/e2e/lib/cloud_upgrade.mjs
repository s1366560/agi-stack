// Each update is compiled from a staged guest with an observable change.
// Keep the host process, device and provider settings alive across both swaps.
import assert from 'node:assert/strict';
import {writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {fixtureSource} from './packaged_fixture.mjs';
import {installLocalPluginAndWait} from './scenario_helpers.mjs';
import {packageVersion} from './signed_packages.mjs';

function nextPackage(kit,id) {
  const {dir,read,manifest}=fixtureSource(kit.stage,id);
  const prior=packageVersion(kit.pack(id));
  const parts=prior.split('.');
  parts[2]=String(Number(parts[2])+1);
  const next=parts.join('.');
  for(const file of [manifest,'backend/Cargo.toml']){
    const updated=read(file).replace('version = "'+prior+'"','version = "'+next+'"');
    assert.notEqual(updated,read(file));
    writeFileSync(join(dir,file),updated);
  }
  const [file,before,after]=id==='cloud-edge' ? [
    'backend/src/guest.rs','Ok(json!(st))',
    'let mut v=json!(st); v["guest_release"]=json!("second"); Ok(v)',
  ] : [
    'backend/src/guest/config.rs','Ok(response(200, dto))',
    'let mut v=json!(dto); v["guest_release"]=json!("second"); Ok(response(200,v))',
  ];
  const updated=read(file).replace(before,after);
  assert.notEqual(updated,read(file));
  writeFileSync(join(dir,file),updated);
  const archive=kit.pack(id,dir);
  assert.equal(packageVersion(archive),next);
  return archive;
}

export async function verifyCloudReleases(kit,host,checkState) {
  const pid=host.child.pid;
  const get=path=>host.json('GET',path);
  const control=id=>'/api/v1/plugins/agistack.'+id;
  const release=id=>get(control(id)+'/release');
  const status=id=>get('/api/v1/p/agistack.'+id+'/status');
  const checkTask=task=>{
    assert.equal(task.status,'done',task.error);
    assert.equal(task.needs_restart,false);
    assert.equal(host.child.pid,pid);
  };
  for(const [id,other] of [['cloud-sandbox','cloud-edge'],['cloud-edge','cloud-sandbox']]){
    const archive=nextPackage(kit,id);
    const unchanged=await release(other);
    const before=await release(id);
    assert.equal((await status(id)).guest_release,undefined);
    checkTask(await installLocalPluginAndWait(host,archive,{acceptRisk:false}));
    const current=await release(id);
    assert.notEqual(current.artifact,before.artifact);
    assert.equal(current.previous_artifact,before.artifact);
    assert.equal((await status(id)).guest_release,'second');
    assert.deepEqual(await release(other),unchanged);
    await checkState();

    const job=await host.json('POST',control(id)+'/rollback/'+current.revision,{json:{}});
    checkTask(await host.pollPluginTask(job.id));
    const restored=await release(id);
    assert.equal(restored.artifact,before.artifact);
    assert.notEqual(restored.revision,current.revision);
    assert.equal((await status(id)).guest_release,undefined);
    assert.deepEqual(await release(other),unchanged);
    await checkState();
  }
}
