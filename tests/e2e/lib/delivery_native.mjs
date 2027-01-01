// Build a second native program from its own app, with the test release in
// its MCP initialize response. Keep both the host and its siblings untouched.
import {execFileSync} from 'node:child_process';
import {copyFileSync, cpSync, mkdirSync, readFileSync, writeFileSync} from 'node:fs';
import {join, resolve} from 'node:path';
import {REPO_ROOT} from './env.mjs';

export function compileProgram(stage, source, id, version) {
  const program = 'agistack-' + id + '-mcp';
  const app = join(REPO_ROOT,'apps',id+'-mcp');
  const dir = join(stage,'build-' + id);
  const os = process.platform === 'darwin' ? 'macos' : process.platform;
  const arch = {arm64:'aarch64', x64:'x86_64'}[process.arch] ?? process.arch;
  const suffix = process.platform === 'win32' ? '.exe' : '';
  mkdirSync(dir);
  cpSync(join(app,'src'),join(dir,'src'),{recursive:true});
  copyFileSync(join(REPO_ROOT,'Cargo.lock'),join(dir,'Cargo.lock'));
  const draft = readFileSync(join(app,'Cargo.toml'),'utf8')
    .split('[dev-dependencies]')[0]
    .replace(/^version(?:\.workspace)? = .+$/m, 'version = "'+version+'"')
    .replace(/path = "(\.\.\/.+?)"/g, (_,path) => 'path = ' + JSON.stringify(resolve(app,path)))
    .replace('[[bin]]\nname = "' + program + '"','[[bin]]\nname = "delivery-' + id + '"');
  const dependencies = readFileSync(join(REPO_ROOT,'Cargo.toml'),'utf8')
    .split('[workspace.package]')[1].split('[profile.dev]')[0].split('\n')
    .filter(line=>line.startsWith('[') || (line.includes(' = ') &&
      draft.includes(line.split(' = ')[0] + '.workspace = true'))).join('\n');
  const manifest = join(dir,'Cargo.toml');
  writeFileSync(manifest,draft + '\n[workspace]\n[workspace.package]\n' + dependencies +
    '\n[profile.dev]\ndebug = 0\nincremental = false\n[profile.dev.package."'+program+'"]\nstrip = "symbols"\n');
  const target = resolve(process.env.CARGO_TARGET_DIR ?? join(REPO_ROOT,'target'));
  execFileSync('cargo',['build','--offline','--manifest-path',manifest,'--target-dir',target],
    {stdio:['ignore','ignore','inherit']});
  const out = join(source,'programs',os+'-'+arch);
  mkdirSync(out,{recursive:true});
  copyFileSync(join(target,'debug','delivery-'+id+suffix),join(out,program+suffix));
}
