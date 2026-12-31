// Disposable plugin sources for the real CLI. A helper fixture goes through
// hashing, signing, extraction and verification, exactly like a release binary.
import { copyFileSync, cpSync, existsSync, mkdirSync, readFileSync, symlinkSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { REPO_ROOT } from './env.mjs';

// Cargo applies profiles only at a workspace root. A disposable upgrade
// fixture is its own workspace, so carry over the checkout's size, LTO and
// panic settings without inheriting overrides for unrelated native crates.
function releaseProfile() {
  const workspace = readFileSync(join(REPO_ROOT, 'Cargo.toml'), 'utf8');
  const profile = workspace.split(/(?=^\[)/m).find(section => section.startsWith('[profile.release]'));
  if (!profile) throw new Error('Missing workspace [profile.release] for upgrade fixture');
  return profile.split(/\r?\n/).filter(line => line.trim() && !line.trim().startsWith('#')).join('\n');
}

export function fixtureSource(stage, id, name = 'release-' + id) {
  const source = join(REPO_ROOT, 'plugins', 'agistack.' + id);
  const dir = join(stage, name);
  const backend = join(dir, 'backend');
  for (const part of ['locale', 'ui/src', 'backend/src']) {
    if (!existsSync(join(source, part))) continue;
    mkdirSync(join(dir, part), {recursive:true});
    cpSync(join(source, part), join(dir, part), {recursive:true});
  }
  if (existsSync(join(dir, 'ui'))) symlinkSync(join(source, 'ui/node_modules'), join(dir, 'ui/node_modules'), 'dir');
  const read = file => readFileSync(join(source, file), 'utf8');
  const cargo = read('backend/Cargo.toml').replace(/path\s*=\s*"(\.\.[^"]+)"/g, (_, path) =>
    'path = ' + JSON.stringify(resolve(source, 'backend', path)));
  writeFileSync(join(backend, 'Cargo.toml'), cargo + '\n[workspace]\n\n' + releaseProfile() + '\n');
  copyFileSync(join(REPO_ROOT, 'Cargo.lock'), join(backend, 'Cargo.lock'));
  const manifest = 'agistack-plugin.toml';
  writeFileSync(join(dir, manifest), read(manifest));
  return {dir, backend, read, manifest};
}

export function stageCuaFixture(dir, path) {
  const os = {darwin:'macos', linux:'linux', win32:'windows'}[process.platform];
  const arch = {arm64:'aarch64', x64:'x86_64'}[process.arch];
  if (!os || !arch) throw new Error('Unsupported desktop test target');
  const programs = join(dir, 'programs', os + '-' + arch);
  mkdirSync(programs, {recursive:true});
  const target = join(programs, 'agistack-cua-helper' + (os === 'windows' ? '.exe' : ''));
  copyFileSync(path, target);
}

// Reproduce the previous service ABI using the same checkout and signer as
// the v3 release. The agent's pre-stream contract predates the desktop checks and inline review.
export function legacyServiceManifest(manifest, id, schema = '2.1') {
  const [port, contract] = {
    'agent-runtime': ['harness', '^1.2.0'],
    'llm-router': ['model_provider', '^0.3.8'],
  }[id];
  return manifest.replace('schema_version = "3.0"', 'schema_version = "' + schema + '"')
    .replace(/^\[delivery\]\n[\s\S]*?(?=^\[)/m, '')
    .replace(/^required_capabilities = .+$/m, '[compatibility.service_contracts]\n' + id + ' = "' + contract + '"')
    .replace('"event:request:host.' + port + '"', '"event:request:host.service.' + id + '"');
}

// Upgrade fixtures change versions only in the disposable stage. Keep both
// metadata sources aligned so the same fixtures also pass CLI check --strict.
export function writeFixtureManifest(dir, manifest) {
  const version = manifest.match(/^version = "([^"]+)"$/m)?.[1];
  if (!version) throw new Error('Missing staged plugin version');
  const cargo = join(dir, 'backend/Cargo.toml');
  const source = readFileSync(cargo, 'utf8');
  const updated = source.replace(/^version = "[^"]+"$/m, 'version = "' + version + '"');
  if (updated !== source) writeFileSync(cargo, updated);
  writeFileSync(join(dir, 'agistack-plugin.toml'), manifest);
}
