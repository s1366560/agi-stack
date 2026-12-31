// A signed package, real Cloud login and encrypted vault. The control endpoint
// is a local fixture, so no paid requests or external credentials are needed.
import assert from 'node:assert/strict';
import { createServer } from 'node:http';
import { test } from 'node:test';
import { randomSecret } from './lib/env.mjs';
import { provisionTenantActors, startCloudWithSuperadmin } from './lib/scenario_helpers.mjs';
import { signedPackages } from './lib/signed_packages.mjs';

test('signed evals uses scoped Cloud credentials and a trusted principal', async t => {
  const kit = signedPackages();
  const token = randomSecret();
  const providerKey = randomSecret();
  const seen = [];
  const active = new Map();
  const control = createServer(async (request, response) => {
    if (request.method !== 'POST' || request.url !== '/internal/v1/evals'
        || request.headers.authorization !== 'Bearer ' + token) {
      response.writeHead(403).end();
      return;
    }
    let raw = '';
    for await (const chunk of request) raw += chunk;
    const payload = JSON.parse(raw);
    const ids = active.get(payload.tenant_id) ?? {deepseek:null,openai:null};
    const binding = request.headers['x-evals-deepseek-id'];
    if (payload.path === '/credentials/active' || payload.path === '/credentials/activate') {
      assert.equal(request.headers['x-evals-deepseek'], undefined);
      assert.equal(request.headers['x-evals-openai'], undefined);
      assert.equal(raw.includes(providerKey), false);
      if (payload.path === '/credentials/active') {
        assert.equal(payload.method, 'GET');
        assert.equal(payload.body, null);
      } else {
        assert.equal(payload.method, 'POST');
        const change = payload.body;
        assert.equal(change.provider, 'deepseek');
        assert.equal(change.previous, ids.deepseek);
        if (change.binding !== null) assert.match(change.binding, /^[a-f0-9]{32}$/);
        ids.deepseek = change.binding;
        active.set(payload.tenant_id, ids);
      }
      response.writeHead(200, {'content-type':'application/json'});
      response.end(JSON.stringify(ids));
      return;
    }
    assert.equal(binding ?? null, ids.deepseek);
    seen.push({
      payload, binding,
      submitted: request.headers['x-evals-deepseek'] === providerKey,
      keyPresent: !!request.headers['x-evals-deepseek'] || !!request.headers['x-evals-openai'],
      leaked: raw.includes(providerKey) || raw.includes(token),
    });
    response.writeHead(200, {'content-type':'application/json'});
    response.end(JSON.stringify({providers: request.headers['x-evals-providers'] || ''}));
  });
  await new Promise(resolve => control.listen(0, '127.0.0.1', resolve));
  t.after(() => {
    control.close();
    kit.cleanup();
  });
  const {host, adminAuth} = await startCloudWithSuperadmin(t, {
    adminPassword: randomSecret() + '!Aa',
    hostOpts: {
      ...kit.options, profile: 'cloud',
      env: {
        ...kit.options.env,
        AGISTACK_EVALS_CONTROL_URL: 'http://127.0.0.1:' + control.address().port,
        AGISTACK_EVALS_CONTROL_TOKEN: token,
      },
    },
  });
  await kit.install(host, ['evals'], adminAuth);
  const {plugins} = await host.json('GET', '/api/v1/plugins', {auth: adminAuth});
  const installed = plugins.find(p => p.id === 'agistack.evals');
  assert.ok(installed.permissions_granted.includes('event:request:host.eval_transport'));
  assert.ok(!installed.permissions_granted.some(grant => grant.includes('host.service.')));
  const {owner, member, viewer} = await provisionTenantActors(host, adminAuth, {
    tenantId: 'evals', tenantName: 'Evaluations',
  });
  const root = '/api/v1/p/agistack.evals';
  const key = {provider:'deepseek', api_key:providerKey};
  const credentials = (actor, json) =>
    host.request('POST', root + '/credentials', {auth:actor.auth, json});
  assert.equal((await credentials(member, key)).status, 403);
  assert.deepEqual((await credentials(owner, key)).json, {providers:['deepseek']});
  const catalog = await host.json('GET', root + '/catalog', {
    auth: viewer.auth, headers: {'x-evals-openai':'untrusted', 'x-evals-providers':'untrusted', 'x-evals-deepseek-id':'injected'},
    query: {tenant_id:'different'},
  });
  assert.equal(catalog.providers, 'deepseek');
  assert.equal(seen[0].payload.tenant_id, 'evals');
  assert.equal(seen[0].payload.user_id, viewer.user.id);
  assert.equal(seen[0].payload.role, 'viewer');
  assert.ok(seen[0].payload.project_id);
  assert.equal(seen[0].keyPresent, false);
  assert.equal((await host.json('GET', root + '/catalog', {auth:adminAuth})).providers, '');
  const retry = root + '/runs/example/retry';
  const json = {request_id:'retry-one'};
  assert.equal((await host.request('POST', retry, {auth: viewer.auth, json})).status, 403);
  assert.equal((await host.request('POST', retry, {auth: member.auth,
    json: {...json, tenant_id:'another'}})).status, 400);
  assert.equal(seen.length, 2);
  await host.json('POST', retry, {auth: member.auth, json});
  assert.equal(seen[2].submitted, true);
  assert.equal(seen[2].payload.path, '/runs/example/retry');
  assert.deepEqual((await credentials(owner, {provider:'deepseek',api_key:null})).json, {providers:[]});
  assert.equal(seen[2].binding, seen[0].binding);
  assert.equal(active.get('evals').deepseek, null);
  assert.equal((await host.json('GET', root + '/catalog', {auth:member.auth})).providers, '');
  assert.equal(seen[3].binding, undefined);
  assert.equal(seen[3].keyPresent, false);
  assert.ok(seen.every(call => !call.leaked));
});
