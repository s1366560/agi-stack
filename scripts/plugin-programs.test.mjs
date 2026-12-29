import assert from 'node:assert/strict';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import {
  COMPANION_MAX_BYTES,
  COMPANION_SUM_MAX_BYTES,
  MIB,
  PROGRAM_SPECS,
  assemblePrograms,
  checkCompanionSizes,
  checkSizes,
} from './plugin-programs.mjs';

const TARGETS = [
  'linux-x86_64',
  'linux-aarch64',
  'macos-x86_64',
  'macos-aarch64',
  'windows-x86_64',
  'windows-aarch64',
];

function stubBinary(target, byteLength = 128) {
  const [os, arch] = target.split('-');
  const arm = arch === 'aarch64';
  const buf = Buffer.alloc(Math.max(128, byteLength));
  if (os === 'linux') {
    buf.set([0x7f, 0x45, 0x4c, 0x46, 2, 1]);
    buf.writeUInt16LE(arm ? 183 : 62, 18);
  } else if (os === 'macos') {
    buf.writeUInt32LE(0xfeedfacf, 0);
    buf.writeUInt32LE(arm ? 0x100000c : 0x1000007, 4);
  } else {
    buf.write('MZ', 0);
    buf.writeUInt32LE(80, 60);
    buf.write('PE', 80);
    buf.writeUInt16LE(arm ? 0xaa64 : 0x8664, 84);
  }
  return buf;
}

function makeFixture(t) {
  const root = mkdtempSync(join(tmpdir(), 'plugin-programs-unit-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const downloads = join(root, 'downloads');
  const plugins = join(root, 'plugins');

  for (const spec of [
    { plugin: 'browser', program: 'agistack-browser-mcp' },
    { plugin: 'lsp', program: 'agistack-lsp-mcp' },
    { plugin: 'opensky', program: 'agistack-opensky-ui' },
  ]) {
    mkdirSync(join(plugins, `agistack.${spec.plugin}`), { recursive: true });
    for (const target of TARGETS) {
      const targetDir = join(downloads, `mcp-${target}`);
      mkdirSync(targetDir, { recursive: true });
      const fileName = spec.program + (target.startsWith('windows-') ? '.exe' : '');
      writeFileSync(join(targetDir, fileName), stubBinary(target));
    }
  }
  return { root, downloads, plugins };
}

test('checkCompanionSizes accepts 6 x 9 MiB and rejects 9 MiB + 1 byte, empty, > 54 MiB, or 64 MiB total', () => {
  assert.equal(COMPANION_MAX_BYTES, 9 * MIB);
  assert.equal(COMPANION_SUM_MAX_BYTES, 54 * MIB);

  assert.doesNotThrow(() => checkCompanionSizes(Array(6).fill(9 * MIB)));
  assert.doesNotThrow(() => checkCompanionSizes(Array(6).fill(4 * MIB)));

  assert.throws(() => checkCompanionSizes([]), /at least one/i);
  assert.throws(() => checkCompanionSizes([0]), /9 MiB/);
  assert.throws(() => checkCompanionSizes([9 * MIB + 1]), /9 MiB/);
  assert.throws(() => checkCompanionSizes([...Array(5).fill(9 * MIB), 9 * MIB + 1]), /9 MiB/);
  assert.throws(() => checkCompanionSizes(Array(8).fill(8 * MIB)), /64 MiB/);
  assert.throws(() => checkCompanionSizes([...Array(6).fill(9 * MIB), 1]), /54 MiB/);
});

test('checkSizes preserves MCP 48 MiB per-program and 64 MiB total limits', () => {
  assert.doesNotThrow(() => checkSizes([48 * MIB, 2 * MIB]));
  assert.throws(() => checkSizes([0]), /48 MiB/);
  assert.throws(() => checkSizes([48 * MIB + 1]), /48 MiB/);
  assert.throws(() => checkSizes([33 * MIB, 32 * MIB]), /64 MiB/);
});

test('assemblePrograms copies MCP programs and agistack-opensky-ui(.exe) for all 6 targets', (t) => {
  assert.deepEqual(
    PROGRAM_SPECS.map((s) => `${s.plugin}:${s.program}:${s.kind}`),
    [
      'browser:agistack-browser-mcp:mcp',
      'lsp:agistack-lsp-mcp:mcp',
      'opensky:agistack-opensky-ui:companion',
    ],
  );

  const { downloads, plugins } = makeFixture(t);
  assemblePrograms(downloads, plugins);

  for (const target of TARGETS) {
    const ext = target.startsWith('windows-') ? '.exe' : '';
    const openskyBin = join(plugins, 'agistack.opensky', 'programs', target, `agistack-opensky-ui${ext}`);
    assert.equal(existsSync(openskyBin), true, `missing ${openskyBin}`);
    assert.deepEqual(readFileSync(openskyBin), stubBinary(target));

    const browserBin = join(plugins, 'agistack.browser', 'programs', target, `agistack-browser-mcp${ext}`);
    assert.equal(existsSync(browserBin), true, `missing ${browserBin}`);
    const lspBin = join(plugins, 'agistack.lsp', 'programs', target, `agistack-lsp-mcp${ext}`);
    assert.equal(existsSync(lspBin), true, `missing ${lspBin}`);
  }
});

test('assemblePrograms rejects missing, wrong-arch, wrong-format, truncated, or > 9 MiB agistack-opensky-ui binaries', (t) => {
  for (const bad of [null, stubBinary('windows-aarch64'), stubBinary('macos-x86_64'), Buffer.from('MZ')]) {
    const { downloads, plugins } = makeFixture(t);
    const winFile = join(downloads, 'mcp-windows-x86_64', 'agistack-opensky-ui.exe');
    if (bad === null) rmSync(winFile);
    else writeFileSync(winFile, bad);
    assert.throws(() => assemblePrograms(downloads, plugins), /windows-x86_64/);
  }

  // Oversize (> 9 MiB) companion binary must be rejected atomically before mutating any plugin.
  const { downloads, plugins } = makeFixture(t);
  const linuxFile = join(downloads, 'mcp-linux-x86_64', 'agistack-opensky-ui');
  writeFileSync(linuxFile, stubBinary('linux-x86_64', 9 * MIB + 1));
  assert.throws(() => assemblePrograms(downloads, plugins), /9 MiB/);
  assert.equal(existsSync(join(plugins, 'agistack.opensky', 'programs')), false);
  assert.equal(existsSync(join(plugins, 'agistack.browser', 'programs')), false);
});
