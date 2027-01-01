// Generate a real, compatible second build without changing repository versions.
// The probe is compiled into the disposable guest only. Keep routes and grants
// identical so the test cannot depend on adding a privileged Host operation.
import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {copyFileSync, cpSync, existsSync, readFileSync, readdirSync, writeFileSync} from 'node:fs';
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
    const ui = join(source, 'ui', 'package.json');
    if (existsSync(ui)) {
      const pkg = JSON.parse(readFileSync(ui, 'utf8'));
      writeFileSync(ui, JSON.stringify({...pkg, version}, null, 2) + '\n');
    }
    const manifest = join(source, 'agistack-plugin.toml');
    writeFileSync(manifest, update(readFileSync(manifest, 'utf8'))
      .replace(/^name = ".*"$/m, 'name = "' + base.name + ' ' + version + '"'));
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
  // Evals intentionally never sees query strings or request headers. Its
  // disposable catalog handler can instead demonstrate the new behavior
  // through the existing, read-authorized route without changing that rule.
  const probe = id === 'evals'
    ? 'req.method == "GET" && req.relative_path == "/catalog" && req.query.is_empty()'
    : `req.query.get("${probeKey}").map(String::as_str) == Some("1")`;
  const code = method === 'activate'
    ? 'assert_eq!(Self::manifest().version, "' + version + '");'
    : `if ${probe} {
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

// A two-stage run may pack in parallel before handing the same run's unsigned
// outputs to the test. Always sign fresh copies with this test's private key.
export function packRelease(kit, id, patched) {
  const inputs = process.env.AGISTACK_E2E_DELIVERY_INPUTS;
  if (!inputs) return patched ? kit.pack(id, patchSource(kit.stage, id)) : kit.pack(id);
  const dir = join(inputs, patched ? 'patch' : 'base', id);
  const archives = readdirSync(dir).filter(file => file.endsWith('.agipkg'));
  assert.equal(archives.length, 1, dir);
  const target = join(kit.stage, archives[0]);
  copyFileSync(join(dir, archives[0]), target);
  const manifest = JSON.parse(execFileSync('tar', ['-xzOf', target, 'agistack-plugin.json']));
  const expected = descriptor(id);
  assert.equal(manifest.id, expected.id);
  assert.equal(manifest.version, patched ? patchVersion(expected.version) : expected.version);
  kit.cli('sign', target, '--key', join(kit.stage, 'publisher.key'));
  kit.cli('verify', target, '--trusted-keys', join(kit.stage, 'trusted.json'));
  return target;
}
