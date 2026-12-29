import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { chmodSync, existsSync, readFileSync, symlinkSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';

import { createSyntheticWorkspace } from './plugin-governance/fixtures.mjs';

const cli = join(import.meta.dirname, 'ci-plugin-pack.mjs');

function fixture(t) {
  const { root, write } = createSyntheticWorkspace(t);
  function plugin(name, body = '') {
    const id = 'agistack.' + name;
    write(`plugins/${id}/agistack-plugin.toml`, `id = "${id}"\nversion = "1.2.3"\n${body}\n`);
    return id;
  }

  // Record actual Host invocations and produce a different failure mode per test plugin.
  const host = 'target/debug/agistack-host';
  write(host, `#!/usr/bin/env node
const assert = require('node:assert/strict');
const fs = require('node:fs');
const path = require('node:path');
const id = path.basename(process.argv[4]);
const dir = path.join(process.env.RUNNER_TEMP, 'unsigned', id);
assert.deepEqual(process.argv.slice(2), ['plugin', 'pack', 'plugins/' + id, '--out-dir', dir]);
assert.equal(fs.realpathSync(process.env.AGISTACK_SDK_ROOT), fs.realpathSync(process.cwd()));
fs.appendFileSync('calls', id + '\\n');
const file = path.join(dir, id + '-1.2.3.agipkg');
switch (id) {
  case 'agistack.missing': break;
  case 'agistack.empty': fs.writeFileSync(file, ''); break;
  case 'agistack.other': fs.writeFileSync(path.join(dir, id + '-1.2.2.agipkg'), 'old'); break;
  case 'agistack.link': fs.symlinkSync(__filename, file); break;
  case 'agistack.extra': fs.writeFileSync(path.join(dir, 'other.agipkg'), 'extra');
  default: fs.writeFileSync(file, 'unsigned');
}
if (id === 'agistack.failed') process.exitCode = 1;
`);
  chmodSync(join(root, host), 0o755);
  const run = (mode, ids, native = 'false') => {
    write('output', '');
    write('summary', '');
    write('calls', '');
    const result = spawnSync(process.execPath, [cli, mode], {
      cwd: root, encoding: 'utf8',
      env: {
        ...process.env, AGISTACK_SDK_ROOT: root, RUNNER_TEMP: root,
        PLUGIN_IDS: typeof ids === 'string' ? ids : JSON.stringify(ids), NATIVE: native,
        GITHUB_OUTPUT: join(root, 'output'), GITHUB_STEP_SUMMARY: join(root, 'summary'),
      },
    });
    assert.ifError(result.error);
    const read = file => readFileSync(join(root, file), 'utf8');
    return {
      status: result.status, log: result.stdout + result.stderr,
      output: read('output'), summary: read('summary'), calls: read('calls').trim().split('\n').filter(Boolean),
    };
  };
  return { root, write, plugin, run };
}

test('--tools takes the union of the selected manifests without running the Host', t => {
  const { plugin, run } = fixture(t);
  const plain = plugin('plain');
  const js = plugin('js', '[runtime]\nkind = "wasm_js"');
  const ui = plugin('ui', '[assets]\nui_dir = "ui"');
  for (const [ids, wasm, needsJs] of [
    [[plain], false, false], [[js], false, true], [['agistack.bot'], true, false],
    [[plain, ui, 'agistack.bot'], true, true],
  ]) {
    const result = run('--tools', ids);
    assert.equal(result.status, 0, result.log);
    assert.equal(result.output, `wasm=${wasm}\njs=${needsJs}\n`);
    assert.deepEqual(result.calls, []);
  }
});

test('both modes reject unsafe batches and inconsistent native plans before any build', t => {
  const { plugin, run } = fixture(t);
  const plain = plugin('plain');
  const seven = Array.from({ length: 7 }, (_, n) => plugin('item-' + n));
  for (const [ids, native] of [
    ['['], ['null'], ['"agistack.plain"'], [[]], [seven], [[plain, plain]], [[null]],
    [[plain, 'agistack.missing']], [['../agistack.plain']], [[plain + '\npackage_5=spoof']],
    [['agistack.lsp']], [[plain], 'TRUE'], [[plain], 'true'], [['agistack.lsp', plain], 'true'],
  ]) {
    const result = run('--pack', ids, native);
    assert.equal(result.status, 1, result.log);
    assert.equal(result.output, '');
    assert.deepEqual(result.calls, []);
  }
  assert.equal(run('--tools', [plain, plain]).status, 1);
  assert.equal(run('--tools', ['agistack.lsp'], 'true').status, 0);
  for (const body of ['', '[[runtime.mcp_servers]]\nprogram = "undeclared"',
    '[ui.native_companion]\nprogram = "agistack-lsp-mcp"']) {
    const lsp = plugin('lsp', body);
    assert.equal(run('--tools', [lsp], 'true').status, 1);
  }
});

test('a manifest symlink cannot make a plugin eligible for an upload', t => {
  const { root, write, run } = fixture(t);
  write('plugins/agistack.alias/real.toml', 'id = "agistack.alias"\nversion = "1.2.3"\n');
  symlinkSync('real.toml', join(root, 'plugins/agistack.alias/agistack-plugin.toml'));
  const result = run('--pack', ['agistack.alias']);
  assert.equal(result.status, 1);
  assert.equal(result.output, '');
  assert.deepEqual(result.calls, []);
});

test('--pack strictly builds one separate unsigned archive per ID in the original order', t => {
  const { plugin, run } = fixture(t);
  const ids = ['z', 'a', 'b', 'c', 'd', 'e'].map(name => plugin(name));
  const result = run('--pack', ids);
  assert.equal(result.status, 0, result.log);
  assert.deepEqual(result.calls, ids);
  assert.equal(result.output, ids.map((id, i) => `package_${i}=${id}\n`).join(''));
  for (const id of ids) assert.ok(result.summary.includes(id));
});

test('a failed Host command cannot expose a leftover archive or block a later upload', t => {
  const { plugin, run } = fixture(t);
  const ids = [plugin('first'), plugin('failed'), plugin('last')];
  const result = run('--pack', ids);
  assert.equal(result.status, 1);
  assert.deepEqual(result.calls, ids);
  assert.equal(result.output, 'package_0=agistack.first\npackage_2=agistack.last\n');
  assert.match(result.log, /::error.*agistack\.failed/);
  assert.match(result.summary, /agistack\.failed.*fail/i);
});

test('missing, empty, extra, symlinked and wrong-version archives never produce upload outputs', t => {
  const { plugin, run } = fixture(t);
  const ids = ['missing', 'empty', 'extra', 'link', 'other', 'ok'].map(name => plugin(name));
  const result = run('--pack', ids);
  assert.equal(result.status, 1);
  assert.deepEqual(result.calls, ids);
  assert.equal(result.output, 'package_5=agistack.ok\n');
  assert.equal(result.log.match(/::error/g)?.length, 5);
});

test('native assembly requires all six variants independently for each plugin', t => {
  const { root, plugin, run, write } = fixture(t);
  const id = plugin('opensky', '[ui.native_companion]\nprogram = "agistack-opensky-ui"');
  const cua = plugin('cua', '[runtime.desktop_helper]\nprogram = "agistack-cua-helper"');
  const ids = ['agistack.lsp', id, cua];
  const tools = run('--tools', ids, 'true');
  assert.equal(tools.status, 0, tools.log);
  // The absent LSP binaries must not block the companion or helper.
  for (const [arch, arm] of [['x86_64', false], ['aarch64', true]]) {
    function writePrograms(platform, binary, extension = '') {
      for (const program of ['agistack-opensky-ui', 'agistack-cua-helper']) {
        write(`mcp-artifacts/mcp-${platform}-${arch}/${program}${extension}`, binary);
      }
    }
    const binary = Buffer.alloc(128);
    binary.set([0x7f, 0x45, 0x4c, 0x46, 2, 1]);
    binary.writeUInt16LE(arm ? 183 : 62, 18);
    writePrograms('linux', binary);
    binary.writeUInt32LE(0xfeedfacf);
    binary.writeUInt32LE(arm ? 0x100000c : 0x1000007, 4);
    writePrograms('macos', binary);
    binary.write('MZ');
    binary.writeUInt32LE(80, 60);
    binary.write('PE', 80);
    binary.writeUInt16LE(arm ? 0xaa64 : 0x8664, 84);
    writePrograms('windows', binary, '.exe');
  }
  const result = run('--pack', ids, 'true');
  assert.equal(result.status, 1);
  assert.match(result.log, /::error.*agistack\.lsp/);
  assert.deepEqual(result.calls, [id, cua], result.log);
  assert.equal(result.output, 'package_1=agistack.opensky\npackage_2=agistack.cua\n');
  assert.ok(existsSync(join(root, 'plugins', id, 'programs/windows-aarch64/agistack-opensky-ui.exe')));
  assert.ok(existsSync(join(root, 'plugins', cua, 'programs/windows-aarch64/agistack-cua-helper.exe')));
});
