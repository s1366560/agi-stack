// Exercise a real product route, in addition to the guest version probe. Only
// the signed guest changes. Do not give the patch a new model or workspace API.
import assert from 'node:assert/strict';
import {existsSync, readFileSync, realpathSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {randomUUID} from 'node:crypto';
import {createServer} from 'node:http';
import {patchOpensky, verifyOpensky} from './delivery_opensky.mjs';

// Always use a fresh dummy credential. Configure with activation disabled,
// then construct the broker via the offline auto branch of /test.
export function policyEnv() {
  return {DEEPSEEK_API_KEY:randomUUID()};
}

export function patchPolicy(root, id) {
  if (id === 'opensky') patchOpensky(root);
  const patch = (file, before, after) => {
    const source = join(root, file);
    const base = readFileSync(source, 'utf8');
    const next = base.replace(before, after);
    assert.notEqual(next, base, id + ' policy fixture');
    writeFileSync(source, next);
  };
  if (id === 'llm-router') {
    patch('routing.rs', 'Some("default".into())', 'Some("delivery-model".into())');
    patch('routing.rs', 'Ok(json!("gpt-realtime"))', 'Ok(json!("realtime-fixture"))');
    patch('routing.rs', 'let fallback = !rows.is_empty()',
      'rows.reverse(); rows.truncate(1); let fallback = !rows.is_empty()');
    patch('routing.rs', 'rank(a).cmp(&rank(b))',
      '(a.id == "deepseek-chat", rank(a)).cmp(&(b.id == "deepseek-chat", rank(b)))');
  }
  if (id === 'agent-runtime') {
    patch('policy.rs', 'json!(["Cargo.toml"])', 'json!(["Cargo.toml","pyproject.toml"])');
    patch('policy.rs', 'test means check the project test environment',
      'test means check the Python project test environment');
  }
}

export async function verifyPolicy(host, id, patched, auth) {
  if (id === 'opensky') await verifyOpensky(host, patched, auth);
  const api = '/api/v1/p/agistack.';
  if (id === 'llm-router') {
    const {provider, models} = await host.json('GET', api + id + '/catalog/providers/deepseek', {auth});
    assert.ok(models.length > 1 && models.some(m => m.id === 'deepseek-chat'));
    const selected = patched ? 'deepseek-chat' : 'deepseek-v4-pro';
    assert.equal(provider.default_model_id, selected, 'default from the active ranking policy');
    const configured = await host.json('POST', api + id + '/configure', {
      auth, json:{provider_id:'deepseek', activate:false},
    });
    assert.equal(configured.model_id, selected, 'new bindings use the same policy as the catalog');
    assert.equal(configured.key_saved, false);
    const auto = await host.json('POST', api + id + '/test', {auth, json:{provider:'auto'}});
    assert.equal(auto.ok, true, 'broker construction with the signed routing plan');
    assert.equal(auto.connection_verified, false);
    assert.equal(auto.model, 'auto-broker');
    await verifyDiscovery(host, auth, patched);
    const live = await host.json('GET', api + id + '/realtime', {auth});
    assert.equal(live.providers.find(p => p.id === 'openai')?.default_model,
      patched ? 'realtime-fixture' : 'gpt-realtime');
    return;
  }
  // Local workspace bindings are a desktop-only capability.
  if (id === 'agent-runtime' && !auth) {
    const {workspace_id,revision,current_root} = await host.json('GET', api + 'dev-workspace/workspace');
    assert.equal(current_root, realpathSync(host.workspaceDir));
    const marker = join(current_root, 'pyproject.toml');
    if (!existsSync(marker)) writeFileSync(marker, '[project]\n', {flag: 'wx'});
    const workspace_binding = {workspace_id, revision, folders:[
      {source_root:current_root, path:current_root, branch:null, head:null},
    ]};
    const {available,recommended} = await host.json('POST', api + id + '/starters', {
      json:{workspace_binding, preset_id:null, recommend:false},
    });
    assert.ok(available.includes('files'), 'authorized directory listing');
    assert.equal(available.includes('test'), patched, 'Python project test starter');
    assert.equal(recommended ?? null, null);
  }
}

// Keep provider state unchanged. Exercise the actual /test transport with one
// ephemeral endpoint per probe, including two distinct replicas in parallel.
async function verifyDiscovery(host, auth, patched) {
  const api_key = randomUUID();
  const observed = [];
  let mode;
  const server = createServer((req,res) => {
    observed.push([req.method, req.url]);
    if (req.headers.authorization !== 'Bearer ' + api_key) return res.writeHead(401).end();
    const items = mode === 'live' ? ['deepseek-v4-pro','deepseek-chat','deepseek-chat'] : [];
    res.writeHead(mode === 'missing' ? 404 : 200, {'content-type':'application/json'});
    res.end(JSON.stringify({data:items.map(id => ({id}))}));
  });
  await new Promise((resolve,reject) => server.once('error',reject).listen(0,'127.0.0.1',resolve));
  try {
    const base_url = 'http://127.0.0.1:' + server.address().port + '/v1';
    for (mode of ['live','empty','missing']) {
      const result = await host.json('POST','/api/v1/p/agistack.llm-router/test',{
        auth, json:{provider:'deepseek',model:'deepseek-chat',base_url,api_key},
      });
      assert.deepEqual(observed.splice(0), [['GET','/v1/models']]);
      assert.equal(result.ok, true, mode);
      assert.equal(result.connection_verified, mode === 'live', mode);
      if (patched) assert.deepEqual(result.available_models, ['deepseek-v4-pro'], mode);
      else if (mode === 'live') assert.deepEqual(result.available_models,['deepseek-chat','deepseek-v4-pro']);
      else {
        assert.ok(result.available_models.length > 1 && result.available_models.includes('deepseek-chat'));
        assert.deepEqual(result.available_models, result.available_models.toSorted());
      }
    }
  } finally {
    await new Promise(resolve => {
      server.close(resolve);
      server.closeAllConnections();
    });
  }
}
