// Exercise the enabled graph as well as installation. All failures here must
// precede the desired-state CAS, even while the replicas are catching up.
import assert from 'node:assert/strict';
import {api} from './delivery_catalog.mjs';
import {publish} from './delivery_declarative.mjs';
import {waitUntil} from './env.mjs';

export async function verifyProviderChanges({kit, replicas, post, applied, rejected, synced, desired, store, writeFixture}) {
  const [primary] = replicas;
  const {host,auth} = primary;
  const first = 'fixture.alpha';
  const second = 'fixture.beta';
  const consumer = 'fixture.consumer';
  const target = 'capability:notes';
  const version = '1.0.0';
  const add = async (id, options) => applied(await post(api+'/install',{
    spec:publish(kit,id,version,options),
  }),id);
  const route = id => api+'/'+id;
  await add(first,{provides:[target]});
  await post(route(first)+'/toggle',{enabled:false});
  await synced();
  await add(second,{provides:[target]});
  const revision = async () => (await primary.get(api)).cluster_sync.desired_revision;
  async function enableConflict() {
    const before = await revision();
    const rows = desired(store);
    for (const [path,json] of [
      [route(first)+'/toggle',{enabled:true}],
      [api+'/batch/toggle',{expected_patch_revision:before,changes:[{row_id:first,enabled:true}]}],
    ]) {
      const result = await host.request('POST',path,{auth,json});
      assert.ok(result.status>=400 && result.status<500,path+' '+result.status);
      assert.match(result.text,/conflicting providers? for capability:notes/);
      assert.equal(await revision(),before);
      assert.deepEqual(desired(store),rows);
    }
  }
  // A consumer must not be necessary to discover an exclusive-provider conflict.
  await enableConflict();
  await add(consumer,{dependencies:[{target,optional:false}]});
  await enableConflict();
  const before = await revision();
  const rows = desired(store);
  // An optional edge to an installed consumer closes the cycle. The absent
  // capability in the second update cannot be supplied by a disabled package.
  for(const [patch,opts,reason] of [
    ['1.0.1',{provides:[target], dependencies:[{target:consumer,optional:true}]}, /circular dependency/],
    ['1.0.2',{}, /requires compatible provider/],
  ]) {
    const spec = publish(kit,second,patch,opts);
    const review = await post(api+'/inspect',{spec});
    assert.equal(review.trusted,true);
    await rejected(await post(route(second)+'/update',{
      target_version:patch, local_spec:spec, expected_sha256:review.package_sha256,
      approved_review:review.update_review,
    }),reason);
    assert.equal(await revision(),before);
    assert.deepEqual(desired(store),rows);
  }
  // Replay the old writer's conflicting desired state. Correcting the conflict
  // must not cascade to a consumer that still has a compatible provider.
  const legacy = writeFixture(store,before,where=>`
    UPDATE plugin_desired_rows SET enabled=true WHERE ${where} AND row_id='${first}';
    IF NOT FOUND THEN RAISE EXCEPTION 'missing dormant provider'; END IF;`);
  await waitUntil(async () => {
    const {cluster_sync:sync} = await primary.get(api);
    return sync.desired_revision===legacy && sync.replicas.length===2 &&
      sync.replicas.every(r=>r.applied_revision<legacy && /conflicting provider/.test(r.last_error));
  },{timeoutMs:180000,intervalMs:250,label:'conflicting historical providers on both replicas'});
  await post(route(first)+'/toggle',{enabled:false,cascade:true});
  await synced(legacy+1);
  assert.equal(await revision(),legacy+1);
  // The surviving provider must keep the consumer when the other is removed.
  await applied(await host.json('DELETE',route(first),{auth}),first);
  for (const replica of replicas) {
    const live = await replica.rows();
    for (const id of [second,consumer]) {
      const row = live.find(p=>p.id===id);
      assert.equal(row.state,'active');
      assert.equal(row.version,version);
    }
  }
  for (const id of [consumer,second]) {
    await applied(await host.json('DELETE',route(id),{auth}),id);
  }
  console.log('Cloud rejected conflicting enable, optional cycle and incompatible provider update');
}

// The package version is shared by every instance. Check the signed release,
// both replicas' applied revisions and their live consumers at each boundary.
export async function verifyAliasChanges({kit, replicas, post, applied, rejected, synced, desired, store, writeFixture}) {
  const [primary] = replicas;
  const {host,auth} = primary;
  const id = 'fixture.multi';
  const alias = id+'-second';
  const old = 'fixture.pin-old';
  const next = 'fixture.pin-new';
  const compatible = 'fixture.flexible';
  const base = '1.0.0';
  const patch = '1.0.1';
  const route = api+'/'+id;
  const revision = async () => (await primary.get(api)).cluster_sync.desired_revision;
  const install = async spec => applied(await post(api+'/install',{spec}),spec);
  const consumer = (name,version_range) => install(publish(kit,name,base,{
    dependencies:[{target:alias,optional:false,version_range}],
  }));
  const batch = async changes => post(api+'/batch/toggle',{
    expected_patch_revision:await revision(),changes,
  });
  async function serving(expected,version,...consumers) {
    await synced(expected);
    assert.equal(desired(store)[id][2],version);
    for (const replica of replicas) {
      const {plugins,cluster_sync:sync} = await replica.get(api);
      assert.equal(sync.desired_revision,expected);
      assert.deepEqual(sync.replicas.map(r=>r.applied_revision),[expected,expected]);
      for (const key of [id,alias,...consumers]) {
        const row = plugins.find(p=>p.id===key);
        assert.equal(row?.state,'active',key);
        assert.equal(row.enabled,true,key);
        assert.equal(row.version,key===id || key===alias ? version : base,key);
      }
    }
  }
  async function blocked(operation,version,...consumers) {
    const before = await revision();
    const records = desired(store);
    await serving(before,version,...consumers);
    await rejected(await operation(),/fixture\.multi-second/);
    assert.deepEqual(desired(store),records);
    await serving(before,version,...consumers);
  }
  await install(publish(kit,id,base,{multi_instance:true}));
  await post(api+'/rows',{row_id:alias,plugin_id:id,expected_patch_revision:await revision()});
  await post(api+'/'+alias+'/toggle',{enabled:true});
  await synced();
  await consumer(old,'='+base);
  const spec = publish(kit,id,patch,{multi_instance:true});
  async function upgrade() {
    const review = await post(api+'/inspect',{spec});
    assert.equal(review.trusted,true);
    return post(route+'/update',{target_version:patch,local_spec:spec,
      expected_sha256:review.package_sha256,approved_review:review.update_review});
  }
  const rollback = async () => post(route+'/rollback/'+(await primary.get(route+'/release')).revision);
  await blocked(upgrade,base,old);
  await consumer(compatible,'^1.0.0');
  await batch([{row_id:old,enabled:false}]);
  await synced();
  const start = await revision();
  await applied(await upgrade(),id);
  await serving(start+1,patch,compatible);
  await consumer(next,'='+patch);
  await blocked(rollback,patch,next,compatible);
  await batch([{row_id:next,enabled:false}]);
  await synced();
  const updated = await revision();
  await applied(await rollback(),id);
  await serving(updated+1,base,compatible);
  await batch([{row_id:old,enabled:true}]);
  await serving(updated+2,base,old,compatible);

  // Replay a pre-fix writer that published the new slot despite the old pin.
  // Repair both consumers in one batch against the authoritative package even
  // though neither replica has acknowledged that revision yet.
  const broken = writeFixture(store,updated+2,where=>`
    UPDATE plugin_desired_packages SET
      current_archive_sha256=previous_archive_sha256,current_dir_sha256=previous_dir_sha256,
      current_version=previous_version,previous_archive_sha256=current_archive_sha256,
      previous_dir_sha256=current_dir_sha256,previous_version=current_version,
      parallel_revision=parallel_revision+1 WHERE ${where} AND plugin_id='${id}';
    IF NOT FOUND THEN RAISE EXCEPTION 'missing instance fixture'; END IF;`);
  await waitUntil(async () => {
    const {cluster_sync:sync} = await primary.get(api);
    return sync.desired_revision===broken && sync.replicas.length===2 &&
      sync.replicas.every(r=>r.applied_revision===broken-1 && r.last_error?.includes(alias));
  },{timeoutMs:180000,intervalMs:250,label:'incompatible historical instance on both replicas'});
  await batch([{row_id:old,enabled:false},{row_id:next,enabled:true}]);
  await serving(broken+1,patch,next,compatible);
  for (const key of [old,next,compatible]) {
    await applied(await host.json('DELETE',api+'/'+key,{auth}),key);
  }
  await host.json('DELETE',api+'/rows/'+alias+'?expected_patch_revision='+await revision(),{auth});
  await synced();
  await applied(await host.json('DELETE',route,{auth}),id);
  console.log('Cloud protected instance consumers on upgrade and rollback and repaired a stale selection');
}
