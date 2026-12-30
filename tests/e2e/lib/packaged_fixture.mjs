// Disposable plugin sources for the real CLI. A helper fixture goes through
// hashing, signing, extraction and verification, exactly like a release binary.
import { copyFileSync, cpSync, existsSync, mkdirSync, readFileSync, symlinkSync, writeFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { REPO_ROOT } from './env.mjs';

export function fixtureSource(stage, id) {
  const source = join(REPO_ROOT, 'plugins', 'agistack.' + id);
  const dir = join(stage, 'release-' + id);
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
  writeFileSync(join(backend, 'Cargo.toml'), cargo + '\n[workspace]\n');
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
