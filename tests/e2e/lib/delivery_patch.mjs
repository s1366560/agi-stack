// Generate a real, compatible second build without changing repository versions.
// The probe is compiled into the disposable guest only. Keep routes and grants
// identical so the test cannot depend on adding a privileged Host operation.
import assert from 'node:assert/strict';
import {cpSync, readFileSync, readdirSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {parseToml} from '../../../scripts/plugin-governance/toml.mjs';
import {fixtureSource, writeFixtureManifest} from './packaged_fixture.mjs';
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

export function patchSource(stage, id) {
  const base = descriptor(id);
  const version = patchVersion(base.version);
  const update = text => text.replace(/^version = ".*"$/m, 'version = "' + version + '"');
  if (base.runtime.kind === 'mcp') {
    const source = join(stage, 'release-' + id);
    cpSync(join(REPO_ROOT,'plugins', base.id), source, {recursive:true});
    const manifest = join(source, 'agistack-plugin.toml');
    writeFileSync(manifest, update(readFileSync(manifest, 'utf8')));
    return source;
  }
  const {dir, backend, manifest, read} = fixtureSource(stage, id);
  writeFixtureManifest(dir, update(read(manifest)));
  const root = join(backend, 'src');
  const files = readdirSync(root, {recursive:true}).filter(name => name.endsWith('.rs'))
    .map(name => join(root, name))
    .filter(path => readFileSync(path, 'utf8').includes('impl AgiStackPlugin for'));
  assert.equal(files.length, 1, id);
  const body = readFileSync(files[0], 'utf8');
  const method = base.routes?.length ? 'handle_route' : 'activate';
  const entry = new RegExp('async fn ' + method + '\\([^{]+\\{');
  // Guests without HTTP surfaces must still execute their new activation.
  const code = method === 'activate'
    ? 'assert_eq!(Self::manifest().version, "' + version + '");'
    : `if req.query.get("${probeKey}").map(String::as_str) == Some("1") {
        return Ok(agistack_plugin_sdk::PluginHttpResponse {
            status: 200, headers: Default::default(),
            body: b"${base.id}@${version}".to_vec()
        });
    }`;
  const patched = body.replace(entry, match => match + '\n' + code + '\n');
  assert.notEqual(patched, body, id);
  writeFileSync(files[0], patched);
  return dir;
}
