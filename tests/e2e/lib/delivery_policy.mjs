// Exercise a real product route, in addition to the guest version probe. Only
// the signed guest changes. Do not give the patch a new model or workspace API.
import assert from 'node:assert/strict';
import {existsSync, readFileSync, realpathSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {randomUUID} from 'node:crypto';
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
