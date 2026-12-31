// Invoked by tests/e2e/plugin_evals_pg.py with a disposable PG socket and loopback control endpoint.
import assert from 'node:assert/strict';
import {test} from 'node:test';
import {randomSecret} from './env.mjs';
import {pgFixture} from './plan_pg.mjs';
import {provisionTenantActors, startCloudWithSuperadmin} from './scenario_helpers.mjs';
import {signedPackages} from './signed_packages.mjs';

test('PG tenant auth, project scope and signed evaluation lifecycle with a real control service', async t => {
  const server = process.env.AGISTACK_EVALS_CONTROL_URL;
  const token = process.env.AGISTACK_EVALS_CONTROL_TOKEN;
  assert.equal(new URL(server).hostname,"127.0.0.1");
  const kit = signedPackages();
  let cleanup;
  try {
    const cloud = await startCloudWithSuperadmin(t, {
      adminPassword: randomSecret()+'!Aa',
      hostOpts:{...kit.options,profile:'cloud',bootTimeoutMs:120000,env:{
        ...kit.options.env,...pgFixture(),AGISTACK_PG_PROJECT_ID:'test-evals',
        AGISTACK_REQUIRE_SHARED_VAULT:'1',AGISTACK_VAULT_MASTER_KEY:randomSecret(),
        AGISTACK_EVALS_CONTROL_URL:server,AGISTACK_EVALS_CONTROL_TOKEN:token,
      }},
    });
    const {host,adminAuth} = cloud;
    cleanup = cloud.cleanup;
    await kit.install(host,['evals'],adminAuth);
    const {member,viewer,owner} = await provisionTenantActors(host,adminAuth,
      {tenantId:'evals',tenantName:'Evaluations'});
    const root = '/api/v1/p/agistack.evals';
    const get = (path,auth=member.auth) => host.json('GET',root+path,{auth});
    const post = (path,json,auth=member.auth) => host.json('POST',root+path,{auth,json});
    const status = async (path,auth,json) => (await host.request(json?'POST':'GET',root+path,{auth,json})).status;
    assert.equal(await status('/catalog',null),401);
    const catalog = await get('/catalog');
    assert.equal(catalog.role,'member');
    assert.deepEqual(catalog.providers,[]);
    for (const id of ['bfcl','tau','terminal','swe']) {
      const suite = catalog.suites.find(s=>s.id===id);
      assert.equal(suite.status,'unavailable');
      assert.equal(suite.reason,'dataset_not_installed');
    }
    const body = {name:'PG smoke',cases:[{
      id:'read',prompt:'Read a.txt and return its contents.',files:{'a.txt':'ok'},expected_files:{},
      required_reads:['a.txt'],forbid_writes:true,expected_text:'ok',expected_json:null,
    }]};
    assert.equal(await status('/suites',viewer.auth,body),403);
    const suite = await post('/suites',body);
    assert.equal(suite.status,'draft');
    assert.equal((await get('/catalog',viewer.auth)).suites.some(s=>s.id===suite.id),false);
    assert.equal((await post('/suites/'+suite.id+'/publish',{})).status,'published');
    assert.equal((await get('/catalog',viewer.auth)).suites.some(s=>s.id===suite.id),true);
    // Custom tasks require an isolated runtime, which is intentionally absent.
    // The built-in workspace set uses the signed headless bundle.
    const workspace = catalog.suites.find(s => s.id === 'workspace');
    assert.ok(workspace.agents.includes('agistack'));
    const request = {
      suite_id:workspace.id, agent_ids:['agistack'], model:catalog.models[0].id, profile:'curated',
      timeout_s:30,max_calls:4,rounds:1,concurrency:1,request_id:crypto.randomUUID(),shared:false,
    };
    assert.equal(await status('/runs/estimate',member.auth,request),422);
    const credential = {provider:'deepseek',api_key:randomSecret()};
    assert.equal(await status('/credentials',member.auth,credential),403);
    assert.deepEqual(await post('/credentials',credential,owner.auth),{providers:['deepseek']});
    assert.deepEqual((await get('/catalog')).providers,['deepseek']);
    const isolated = {...request, suite_id:suite.id, request_id:crypto.randomUUID()};
    assert.equal(await status('/runs/estimate',member.auth,isolated),400);
    assert.equal(await status('/runs',member.auth,isolated),400);
    assert.equal((await get('/runs')).runs.length,0);
    const estimate = await post('/runs/estimate',request);
    assert.equal(estimate.trials,workspace.count);
    assert.equal(estimate.max_calls,workspace.count*request.max_calls);
    const run = await post('/runs',request);
    assert.equal(run.status,'queued');
    assert.equal((await post('/runs',request)).id,run.id);
    assert.equal((await get('/runs')).runs.length,1);
    assert.equal((await get('/runs',viewer.auth)).runs.length,0);
    assert.equal(await status('/runs/'+run.id,adminAuth),404);
    assert.equal(await status('/trials/'+run.trials[0].id,viewer.auth),404);
    assert.equal((await get('/trials/'+run.trials[0].id)).trial.status,'queued');
    assert.equal((await post('/runs/'+run.id+'/cancel',{})).status,'cancelled');
    const data = await get('/runs/'+run.id+'/export');
    const trials = data.jsonl.trim().split('\n').map(line => JSON.parse(line));
    assert.equal(trials.length,workspace.count);
    assert.ok(trials.every(row => row.status === 'cancelled'));
    assert.deepEqual(await post('/credentials',{provider:'deepseek',api_key:null},owner.auth),{providers:[]});
    assert.equal((await post('/suites/'+suite.id+'/revoke',{})).status,'revoked');
  } finally {
    await cleanup?.runAll();
    kit.cleanup();
  }
});
