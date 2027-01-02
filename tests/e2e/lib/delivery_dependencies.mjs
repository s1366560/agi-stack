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
