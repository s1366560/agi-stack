// Generate a real, compatible second build without changing repository versions.
// The probe is compiled into the disposable guest only. Keep routes and grants
// identical so the test cannot depend on adding a privileged Host operation.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {copyFileSync, cpSync, existsSync, readFileSync, readdirSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {parseToml} from '../../../scripts/plugin-governance/toml.mjs';
import {fixtureSource, writeFixtureManifest} from './packaged_fixture.mjs';
import {compileProgram} from './delivery_native.mjs';
import {publicManifest, publicProbe} from './delivery_inputs.mjs';
import {patchPolicy} from './delivery_policy.mjs';
import {REPO_ROOT} from './env.mjs';

export const probeKey = 'delivery_probe';

export function descriptor(id) {
  return parseToml(readFileSync(join(REPO_ROOT, 'plugins', 'agistack.' + id, 'agistack-plugin.toml'), 'utf8'));
}

export function patchVersion(version) {
  const parts = version.split('.');
  assert.equal(parts.length, 3);
  return [...parts.slice(0, 2), Number(parts[2]) + 1].join('.');
}

// Keep the negative control separate from both installable delivery builds
// and the incompatible dependency fixture (+2).
export const brokenVersion = id => patchVersion(patchVersion(patchVersion(descriptor(id).version)));

// Change the result of a real operation. The independent activation / route
// probes below remain useful for distinguishing a dispatch failure from a
// regression in the result of that operation.
function patchBusiness(root,id) {
  const prefix = {
    'bot-acp':'PROMPT_PREFIX','bot-agent-bridge':'MESSAGE_PREFIX',
    'ptc-wasm':'OUTPUT_PREFIX','tools-workspace':'READ_PREFIX','memory-graph':'TITLE_PREFIX',
  }[id];
  const edit = prefix ? ['policy.rs','const '+prefix+': &str = "";','const '+prefix+': &str = "[delivery-v2] ";'] : {
    bot:['policy.rs','let system = instruction(observe, direct || report);',
      '$& let system = format!("[delivery-v2] {system}");'],
    rightbar:['lib.rs','(width / 256).clamp(1, 3)','(width / 320).clamp(1, 3)'],
    orchestration:['policy.rs','[Scheduled Trigger: {title}]','[Delivery Trigger: {title}]'],
  }[id];
  if (!edit) return;
  const [file,from,to] = edit;
  const path = join(root,file);
  const original = readFileSync(path,'utf8');
  assert.ok(original.includes(from), id+' business fixture changed');
  writeFileSync(path,original.replace(from,to));
}

export function patchSource(stage, id, broken = false) {
  const base = descriptor(id);
  const version = broken ? brokenVersion(id) : patchVersion(base.version);
  const update = text => text.replace(/^version = ".*"$/m, 'version = "' + version + '"');
  if (base.runtime.kind === 'mcp') {
    const source = join(stage, 'release-' + id);
    cpSync(join(REPO_ROOT,'plugins', base.id), source, {recursive:true});
    // Native packages still carry a backend manifest for the migration host.
    // The same cross-layer version check applies to every publisher input.
    const cargo = join(source, 'backend', 'Cargo.toml');
    if (existsSync(cargo)) writeFileSync(cargo, update(readFileSync(cargo, 'utf8')));
    const ui = join(source, 'ui', 'package.json');
    if (existsSync(ui)) {
      const pkg = JSON.parse(readFileSync(ui, 'utf8'));
      writeFileSync(ui, JSON.stringify({...pkg, version}, null, 2) + '\n');
    }
    const manifest = join(source, 'agistack-plugin.toml');
    writeFileSync(manifest, update(readFileSync(manifest, 'utf8'))
      .replace(/^name = ".*"$/m, 'name = "' + base.name + ' ' + version + '"'));
    compileProgram(stage,source,id,version);
    return source;
  }
  const {dir, backend, manifest, read} = fixtureSource(stage, id, (broken?'negative-':'release-') + id);
  const cargo = join(backend,'Cargo.toml');
  writeFileSync(cargo, update(readFileSync(cargo,'utf8')));
  if (broken && id==='rightbar') {
    // The module still loads and the layout API still responds correctly.
    writeFileSync(join(dir,'ui/src/index.ts'), [
      "export { Bottom } from './Workspace';",
      'export function Rightbar() { console.error("AUDIT_RENDER_FAILURE"); throw new Error("AUDIT_RENDER_FAILURE"); }',
    ].join('\n'));
  } else if (broken && id==='cua') {
    const guest = join(backend,'src/guest.rs');
    const source = readFileSync(guest,'utf8');
    const bad = source.replace('"decide_consent",','return Ok(PluginHttpResponse::not_found()),');
    assert.notEqual(source,bad);
    writeFileSync(guest,bad);
  } else if (broken) {
    assert.equal(id,'workflows');
    const routes = join(backend,'src/guest/routes.rs');
    const source = readFileSync(routes,'utf8');
    const bad = source.replace('("POST", "/workflows") => post_workflows(req, host).await,',
      '("POST", "/workflows") => error_response(400, "CREATE_REGRESSION"),');
    assert.notEqual(source,bad);
    writeFileSync(routes,bad);
  }
  writeFixtureManifest(dir, publicManifest(id,update(read(manifest))));
  const root = join(backend, 'src');
  patchPolicy(root, id);
  patchBusiness(root,id);
  const files = readdirSync(root, {recursive:true}).filter(name => name.endsWith('.rs'))
    .map(name => join(root, name))
    .filter(path => readFileSync(path, 'utf8').includes('impl AgiStackPlugin for'));
  assert.equal(files.length, 1, id);
  const body = readFileSync(files[0], 'utf8');
  const method = base.routes?.length ? 'handle_route' : 'activate';
  const entry = new RegExp('async fn ' + method + '\\([^{]+\\{');
  // Guests without HTTP surfaces must still execute their new activation.
  const probe = `req.query.get("${probeKey}").map(String::as_str) == Some("1")`;
  const code = publicProbe(id,version) ?? (method === 'activate'
    ? 'assert_eq!(Self::manifest().version, "' + version + '");'
    : `if ${probe} {
        return Ok(agistack_plugin_sdk::PluginHttpResponse {
            status: 200, headers: Default::default(),
            body: b"${base.id}@${version}".to_vec()
        });
    }`);
  const patched = body.replace(entry, match => match + '\n' + code + '\n');
  assert.notEqual(patched, body, id);
  writeFileSync(files[0], patched);
  return dir;
}

// A two-stage run may pack in parallel before handing the same run's unsigned
// outputs to the test. Always sign fresh copies with this test's private key.
export function packRelease(kit, id, patched) {
  const inputs = process.env.AGISTACK_E2E_DELIVERY_INPUTS;
  const broken = patched === 'negative';
  if (!inputs && broken) return kit.pack(id, patchSource(kit.stage,id,true));
  if (!inputs) return patched ? kit.pack(id, patchSource(kit.stage, id)) : kit.pack(id);
  const dir = join(inputs, broken ? 'negative' : patched ? 'patch' : 'base', id);
  const archives = readdirSync(dir).filter(file => file.endsWith('.agipkg'));
  assert.equal(archives.length, 1, dir);
  const target = join(kit.stage, archives[0]);
  copyFileSync(join(dir, archives[0]), target);
  const manifest = JSON.parse(execFileSync('tar', ['-xzOf', target, 'agistack-plugin.json']));
  const expected = descriptor(id);
  assert.equal(manifest.id, expected.id);
  assert.equal(manifest.version, broken ? brokenVersion(id) : patched ? patchVersion(expected.version) : expected.version);
  kit.cli('sign', target, '--key', join(kit.stage, 'publisher.key'));
  kit.cli('verify', target, '--trusted-keys', join(kit.stage, 'trusted.json'));
  return target;
}
