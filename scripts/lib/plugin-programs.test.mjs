import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';
import {
  PROGRAM_SPECS,
  assemblePrograms,
  checkCompanionSizes,
  checkSizes,
} from '../plugin-programs.mjs';

const systems = ['linux', 'macos', 'windows'];
const allTargets = systems.flatMap((os) => [`${os}-aarch64`, `${os}-x86_64`]).sort();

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
  t.after(() => rmSync(stage, { recursive: true, force: true }));
  cpSync('rust-toolchain.toml', join(stage, 'rust-toolchain.toml'));

  for (const { plugin, program, kind } of PROGRAM_SPECS) {
    const dir = `agistack.${plugin}`;
    const dst = join(stage, 'plugins', dir);
    mkdirSync(dst, { recursive: true });
    for (const file of ['agistack-plugin.toml', 'locale']) {
      cpSync(join('plugins', dir, file), join(dst, file), { recursive: true });
    }
    const uiSrc = resolve('plugins', dir, 'ui');
    if (existsSync(uiSrc)) {
      const uiDst = join(dst, 'ui');
      mkdirSync(uiDst, { recursive: true });
      for (const file of ['src', 'package.json', 'tsconfig.json']) {
        const srcPath = join(uiSrc, file);
        if (existsSync(srcPath)) cpSync(srcPath, join(uiDst, file), { recursive: true });
      }
      const nodeModules = join(uiSrc, 'node_modules');
      if (existsSync(nodeModules)) symlinkSync(nodeModules, join(uiDst, 'node_modules'), 'dir');
    }
    if (kind === 'companion' || kind === 'helper') {
      const backendSrc = resolve('plugins', dir, 'backend');
      const backendDst = join(dst, 'backend');
      mkdirSync(backendDst, { recursive: true });
      cpSync(join(backendSrc, 'src'), join(backendDst, 'src'), { recursive: true });
      const cargo = readFileSync(join(backendSrc, 'Cargo.toml'), 'utf8').replace(
        /path\s*=\s*"(\.\.[^"]+)"/g,
        (_, relPath) => `path = ${JSON.stringify(resolve(backendSrc, relPath))}`,
      );
      writeFileSync(join(backendDst, 'Cargo.toml'), `${cargo}\n[workspace]\n`);
      cpSync('Cargo.lock', join(backendDst, 'Cargo.lock'));
    }
    for (const os of systems) {
      for (const arch of ['x86_64', 'aarch64']) {
        const dlDir = join(stage, 'downloads', `mcp-${os}-${arch}`);
        mkdirSync(dlDir, { recursive: true });
        writeFileSync(
          join(dlDir, program + (os === 'windows' ? '.exe' : '')),
          stub(os, arch === 'aarch64'),
        );
      }
    }
  }
  return stage;
}

test('all six variants reach signed MCP and native companion packages via the actual plugin CLI', (t) => {
  const stage = fixture(t);
  const source = join(stage, 'plugins');
  assemblePrograms(join(stage, 'downloads'), source);
  const host = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug', 'agistack-host');
  const sharedWasmTarget = process.env.AGISTACK_PLUGIN_WASM_TARGET_DIR
    || resolve(process.env.CARGO_TARGET_DIR || 'target', 'plugin-wasm-staged');
  const cliEnv = {
    ...process.env,
    AGISTACK_SDK_ROOT: resolve('.'),
    AGISTACK_PLUGIN_WASM_TARGET_DIR: sharedWasmTarget,
  };
  const cli = (...args) => execFileSync(host, ['plugin', ...args], { cwd: stage, env: cliEnv, stdio: 'pipe' });
  cli('keygen', '--out', 'test.key');
  writeFileSync(join(stage, 'trust.json'), JSON.stringify([readFileSync(join(stage, 'test.pub'), 'utf8').trim()]));
  for (const { plugin, kind } of PROGRAM_SPECS) {
    const dir = join(source, `agistack.${plugin}`);
    const version = /^version = "(.*?)"/m.exec(readFileSync(join(dir, 'agistack-plugin.toml'), 'utf8'))[1];
    const pkg = `dist/agistack.${plugin}-${version}.agipkg`;
    cli('check', dir, '--strict');
    cli('pack', dir, '--out-dir', 'dist');
    cli('sign', pkg, '--key', 'test.key');
    cli('verify', pkg, '--trusted-keys', 'trust.json');
    const manifest = JSON.parse(execFileSync('tar', ['-xOzf', pkg, 'agistack-plugin.json'], { cwd: stage }));
    if (kind === 'helper') {
      assert.equal(manifest.runtime.desktop_helper.program, 'agistack-cua-helper');
      assert.deepEqual(Object.keys(manifest.runtime.desktop_helper.program_variants).sort(), allTargets);
    } else if (kind === 'companion') {
      assert.equal(manifest.ui.native_companion.program, 'agistack-opensky-ui');
      assert.deepEqual(Object.keys(manifest.ui.native_companion.program_variants).sort(), allTargets);
    } else {
      assert.deepEqual(Object.keys(manifest.runtime.mcp_servers[0].program_variants).sort(), allTargets);
    }
  }
});

test('missing, mismatched and truncated variants cannot silently narrow MCP or companion releases', (t) => {
  for (const binName of ['agistack-browser-mcp.exe', 'agistack-cua-helper.exe', 'agistack-opensky-ui.exe']) {
    for (const data of [null, stub('windows', true), stub('macos', false), Buffer.from('MZ')]) {
      const stage = fixture(t);
      const file = join(stage, 'downloads', 'mcp-windows-x86_64', binName);
      if (data) writeFileSync(file, data);
      else rmSync(file);
      assert.throws(() => assemblePrograms(join(stage, 'downloads'), join(stage, 'plugins')), /windows-x86_64/);
    }
  }
});

test('both MCP and companion per-program and total extracted package limits apply', () => {
  const unit = 1024 * 1024;
  assert.doesNotThrow(() => checkSizes([48 * unit, 2 * unit]));
  assert.throws(() => checkSizes([48 * unit + 1]), /48 MiB/);
  assert.throws(() => checkSizes([33 * unit, 32 * unit]), /64 MiB/);

  assert.doesNotThrow(() => checkCompanionSizes(Array(6).fill(9 * unit)));
  assert.throws(() => checkCompanionSizes([9 * unit + 1]), /9 MiB/);
  assert.throws(() => checkCompanionSizes(Array(8).fill(8 * unit)), /64 MiB/);
});
