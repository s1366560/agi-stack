import assert from 'node:assert/strict';
import {execFileSync} from 'node:child_process';
import {cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {join, resolve} from 'node:path';
import test from 'node:test';
import {assemblePrograms, checkSizes, programsForDispatch, programsForPr} from '../plugin-programs.mjs';

const systems = ['linux', 'macos', 'windows'];
const plugins = ['browser', 'lsp'];

function stub(os, arm) {
  // Only exercise the format detector. These test bytes are never executed.
  const buf = Buffer.alloc(128);
  if (os === 'linux') {
    buf.set([127, 69, 76, 70, 2, 1]);
    buf.writeUInt16LE(arm ? 183 : 62, 18);
  } else if (os === 'macos') {
    buf.writeUInt32LE(0xfeedfacf);
    buf.writeUInt32LE(arm ? 0x100000c : 0x1000007, 4);
  } else {
    buf.write('MZ');
    buf.writeUInt32LE(80, 60);
    buf.write('PE', 80);
    buf.writeUInt16LE(arm ? 0xaa64 : 0x8664, 84);
  }
  return buf;
}

function fixture(t) {
  const stage = mkdtempSync(join(tmpdir(), 'mcp-programs-'));
  t.after(() => rmSync(stage, {recursive:true, force:true}));
  for (const plugin of plugins) {
    const dir = 'agistack.' + plugin;
    const dst = join(stage, 'plugins', dir);
    mkdirSync(dst, {recursive:true});
    for (const file of ['agistack-plugin.toml', 'locale']) {
      cpSync(join('plugins', dir, file), join(dst, file), {recursive:true});
    }
    const uiSrc = resolve('plugins', dir, 'ui');
    if (existsSync(uiSrc)) {
      const uiDst = join(dst, 'ui');
      mkdirSync(uiDst, {recursive:true});
      for (const file of ['src', 'package.json', 'tsconfig.json']) {
        const srcPath = join(uiSrc, file);
        if (existsSync(srcPath)) cpSync(srcPath, join(uiDst, file), {recursive:true});
      }
      const nodeModules = join(uiSrc, 'node_modules');
      if (existsSync(nodeModules)) symlinkSync(nodeModules, join(uiDst, 'node_modules'), 'dir');
    }
    for (const os of systems) for (const arch of ['x86_64', 'aarch64']) {
      const dir = join(stage, 'downloads', 'mcp-' + os + '-' + arch);
      mkdirSync(dir, {recursive:true});
      writeFileSync(join(dir, 'agistack-' + plugin + '-mcp' + (os === 'windows' ? '.exe' : '')),
        stub(os, arch === 'aarch64'));
    }
  }
  return stage;
}

test('all six variants reach signed MCP packages via the actual plugin CLI', t => {
  const stage = fixture(t);
  const source = join(stage, 'plugins');
  assemblePrograms(join(stage, 'downloads'), source);
  const debug = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug');
  const standalone = join(debug, 'agistack-plugin');
  const host = existsSync(standalone) ? standalone : join(debug, 'agistack-host');
  const cli = (...args) => execFileSync(host, ['plugin', ...args], {cwd:stage, stdio:'pipe'});
  cli('keygen', '--out', 'test.key');
  writeFileSync(join(stage, 'trust.json'), JSON.stringify([readFileSync(join(stage, 'test.pub'), 'utf8').trim()]));
  for (const plugin of plugins) {
    const dir = join(source, 'agistack.' + plugin);
    const version = /^version = "(.*?)"/m.exec(readFileSync(join(dir, 'agistack-plugin.toml'), 'utf8'))[1];
    const pkg = 'dist/agistack.' + plugin + '-' + version + '.agipkg';
    cli('check', dir, '--strict');
    cli('pack', dir, '--out-dir', 'dist');
    cli('sign', pkg, '--key', 'test.key');
    cli('verify', pkg, '--trusted-keys', 'trust.json');
    const digest = JSON.parse(cli('payload-digest', pkg, '--trusted-keys', 'trust.json'));
    assert.deepEqual(digest.program_variants[`agistack-${plugin}-mcp`],
      systems.flatMap(os => [os + '-aarch64', os + '-x86_64']).sort());
    const manifest = JSON.parse(execFileSync('tar', ['-xOzf', pkg, 'agistack-plugin.json'], {cwd:stage}));
    assert.deepEqual(Object.keys(manifest.runtime.mcp_servers[0].program_variants).sort(),
      systems.flatMap(os => [os + '-aarch64', os + '-x86_64']).sort());
  }
});

test('missing, mismatched and truncated variants cannot silently narrow the release', t => {
  for (const data of [null, stub('windows', true), stub('macos', false), Buffer.from('MZ')]) {
    const stage = fixture(t);
    const file = join(stage, 'downloads', 'mcp-windows-x86_64', 'agistack-browser-mcp.exe');
    if (data) writeFileSync(file, data);
    else rmSync(file);
    assert.throws(() => assemblePrograms(join(stage, 'downloads'), join(stage, 'plugins')), /windows-x86_64/);
  }
});

test('a standalone v3 MCP release binds the protocol and all six variants to one signature', t => {
  const stage = fixture(t);
  const source = join(stage, 'plugins');
  const dir = join(source, 'agistack.lsp');
  const file = join(dir, 'agistack-plugin.toml');
  const manifest = readFileSync(file, 'utf8');
  const version = /^version = "(.*?)"/m.exec(manifest)[1];
  writeFileSync(file, manifest.replace(/^schema_version = "2.1"/m, 'schema_version = "3.0"') + `
[delivery]
abi_major = 3
data_read_min = 1
data_read_max = 1
data_write = 1
provides = { "capability:lsp" = 1 }
`);
  assemblePrograms(join(stage, 'downloads'), source, ['lsp']);
  const debug = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug');
  const cli = (...args) => execFileSync(existsSync(join(debug, 'agistack-plugin'))
    ? join(debug, 'agistack-plugin') : join(debug, 'agistack-host'), ['plugin', ...args], {cwd:stage});
  cli('keygen', '--out', 'test.key');
  writeFileSync(join(stage, 'trust.json'), JSON.stringify([readFileSync(join(stage, 'test.pub'), 'utf8').trim()]));
  const pkg = 'dist/agistack.lsp-' + version + '.agipkg';
  cli('pack', dir, '--locked', '--out-dir', 'dist');
  cli('sign', pkg, '--key', 'test.key');
  cli('verify', pkg, '--trusted-keys', 'trust.json');
  const signed = JSON.parse(execFileSync('tar', ['-xOzf', pkg, 'agistack-plugin.json'], {cwd:stage}));
  assert.equal(signed.sdk_api_version, '3.0.0');
  assert.equal(signed.delivery.provides['capability:lsp'], 1);
  assert.deepEqual(Object.keys(signed.runtime.mcp_servers[0].program_variants).sort(),
    systems.flatMap(os => [os + '-aarch64', os + '-x86_64']).sort());
  assert.equal(existsSync(join(source, 'agistack.browser/programs')), false);
});

test('both the per-program and total extracted package limits apply', () => {
  const unit = 1024 * 1024;
  assert.doesNotThrow(() => checkSizes([48 * unit, 2 * unit]));
  assert.throws(() => checkSizes([48 * unit + 1]), /48 MiB/);
  assert.throws(() => checkSizes([33 * unit, 32 * unit]), /64 MiB/);
});

test('selected native package still requires six targets without assembling unrelated programs', t => {
  const stage = fixture(t);
  const input = join(stage, 'downloads');
  const out = join(stage, 'plugins');
  const ready = {status: 'READY', needs_mcp_build: true,
    publish_targets: [{is_mcp: true, plugin_id: 'agistack.lsp'}, {is_mcp: false, plugin_id: 'agistack.bot'}]};
  const selection = programsForDispatch(ready);
  assert.deepEqual(selection, ['lsp']);
  rmSync(join(input, 'mcp-linux-x86_64/agistack-browser-mcp'));
  assemblePrograms(input, out, selection);
  assert.equal(existsSync(join(out, 'agistack.browser/programs')), false);
  assert.equal(existsSync(join(out, 'agistack.lsp/programs/windows-aarch64/agistack-lsp-mcp.exe')), true);
  assert.throws(() => assemblePrograms(input, out, ['browser']), /linux-x86_64/);
  assert.throws(() => programsForDispatch({...ready, status: 'BLOCKED'}), /dispatch/);
  assert.throws(() => programsForDispatch({...ready, needs_mcp_build: false}), /Inconsistent/);
  assert.throws(() => programsForDispatch({...ready, publish_targets: [{is_mcp: true, plugin_id: 'agistack.other'}]}), /selection/);
  assert.deepEqual(programsForDispatch({...ready, needs_mcp_build: false, publish_targets: []}), []);
});

test('native PR scope follows changed dependencies and retains both programs on shared inputs', () => {
  const select = (...changedFiles) => programsForPr({repoRoot: resolve('.'), changedFiles});
  assert.deepEqual(select('crates/lsp/src/lib.rs'), ['lsp']);
  assert.deepEqual(select('plugins/agistack.browser/agistack-plugin.toml', '.changesets/browser.json'), ['browser']);
  assert.deepEqual(select('crates/adapters-browser/src/lib.rs'), ['browser']);
  assert.deepEqual(select('apps/lsp-mcp/src/main.rs', 'apps/browser-mcp/src/main.rs'), plugins);
  assert.deepEqual(select('apps/lsp-mcp/src/main.rs', 'crates/core/src/lib.rs'), plugins);
  assert.deepEqual(select('market/release-plan.json'), []);
  assert.deepEqual(select('.changesets/browser.json'), []);
  assert.deepEqual(programsForPr({repoRoot: resolve('.'), changedFiles: ['.changesets/browser.json'], labels: ['ci:full']}), plugins);
  assert.deepEqual(select('plugins/agistack.cua/agistack-plugin.toml'), []);
  assert.deepEqual(programsForPr({repoRoot: resolve('.'), changedFiles: [], diffOk: false}), plugins);
});
