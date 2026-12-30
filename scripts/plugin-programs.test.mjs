import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from 'node:fs';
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
const CLI = join(import.meta.dirname, 'plugin-programs.mjs');
const NATIVE_IDS = ['agistack.browser', 'agistack.cua', 'agistack.lsp', 'agistack.opensky'];

function runCli(root, ...args) {
  return execFileSync(process.execPath, [CLI, ...args], { cwd: root, encoding: 'utf8', stdio: 'pipe' });
}

function select(root, ...args) {
  const output = runCli(root, '--select', ...args).trimEnd();
  const fields = Object.fromEntries(output.split('\n').map(line => line.split('=')));
  return { source: fields.source, ids: JSON.parse(fields.native_ids), programs: fields.programs };
}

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
    { plugin: 'cua', program: 'agistack-cua-helper' },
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

test('select emits a fixed Cargo package list for requested native IDs, with all programs on ambiguity', (t) => {
  const { root, plugins } = makeFixture(t);
  const all = { source: 'build', ids: NATIVE_IDS, programs: 'agistack-browser-mcp agistack-cua-helper agistack-lsp-mcp agistack-opensky-ui' };
  const skip = { source: 'skip', ids: [], programs: '' };
  assert.deepEqual(select(root), all);
  assert.deepEqual(select(root, '--plugins', '[]'), skip);
  assert.deepEqual(select(root, '--plugins', '["agistack.opensky","agistack.browser"]'), {
    source: 'build', ids: ['agistack.browser', 'agistack.opensky'], programs: 'agistack-browser-mcp agistack-opensky-ui',
  });
  for (const bad of ['[', 'null', '"agistack.browser"', '["agistack.lsp","agistack.lsp"]', '["agistack.lsp","../x"]']) {
    assert.deepEqual(select(root, '--plugins', bad), all);
  }
  assert.deepEqual(select(root, '--plugin-dir', './plugins/agistack.lsp'), {
    source: 'build', ids: ['agistack.lsp'], programs: 'agistack-lsp-mcp',
  });
  mkdirSync(join(plugins, 'third-party'));
  assert.deepEqual(select(root, '--plugin-dir', 'plugins/third-party'), skip);
});

test('only a consistent READY dispatch can narrow native builds or reuse published assets', (t) => {
  const { root } = makeFixture(t);
  const dispatchFile = join(root, 'dispatch.json');
  const choose = (doc) => {
    writeFileSync(dispatchFile, JSON.stringify(doc));
    return select(root, '--dispatch', dispatchFile);
  };
  const regular = { plugin_id: 'agistack.bot', is_mcp: false };
  const companion = { plugin_id: 'agistack.opensky', is_mcp: true };
  const ready = { status: 'READY', blockers: [], needs_mcp_build: true, publish_targets: [regular, companion] };
  assert.deepEqual(choose(ready), { source: 'build', ids: ['agistack.opensky'], programs: 'agistack-opensky-ui' });
  assert.deepEqual(choose({ ...ready, needs_mcp_build: false, publish_targets: [regular] }),
    { source: 'published', ids: [], programs: '' });
  const all = select(root);
  for (const invalid of [
    { status: 'BLOCKED' }, { blockers: ['failed'] }, { needs_mcp_build: false },
    { publish_targets: [] }, { publish_targets: [companion, companion] },
    { publish_targets: [{ plugin_id: 'agistack.unknown', is_mcp: true }] },
    { publish_targets: [null] }, { publish_targets: undefined },
    { publish_targets: [{ ...companion, is_mcp: false }], needs_mcp_build: false },
    { publish_targets: [{ ...companion, is_mcp: 'true' }] },
  ]) {
    assert.deepEqual(choose({ ...ready, ...invalid }), all);
  }
  writeFileSync(dispatchFile, '{');
  assert.deepEqual(select(root, '--dispatch', dispatchFile), all);
});

test('CLI assembles exactly the selected programs and requires every target for each', (t) => {
  const { root, downloads, plugins } = makeFixture(t);
  rmSync(join(downloads, 'mcp-windows-x86_64', 'agistack-lsp-mcp.exe'));
  const args = [downloads, '--plugins'];
  for (const bad of ['[]', '["agistack.lsp"]', '["browser"]', '["agistack.browser","agistack.unknown"]']) {
    assert.throws(() => runCli(root, ...args, bad));
  }
  assert.throws(() => runCli(root, ...args));
  assert.throws(() => runCli(root, downloads, '--typo', '["agistack.browser"]'));
  runCli(root, ...args, '["agistack.opensky","agistack.browser"]');
  assert.equal(existsSync(join(plugins, 'agistack.lsp', 'programs')), false);
  for (const target of TARGETS) {
    for (const [plugin, program] of [['browser', 'agistack-browser-mcp'], ['opensky', 'agistack-opensky-ui']]) {
      const binary = program + (target.startsWith('windows') ? '.exe' : '');
      assert.deepEqual(readFileSync(join(plugins, `agistack.${plugin}`, 'programs', target, binary)), stubBinary(target));
    }
  }
});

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
      'cua:agistack-cua-helper:helper',
      'lsp:agistack-lsp-mcp:mcp',
      'opensky:agistack-opensky-ui:companion',
    ],
  );

  const { downloads, plugins } = makeFixture(t);
  assemblePrograms(downloads, plugins);

  for (const target of TARGETS) {
    const ext = target.startsWith('windows-') ? '.exe' : '';
    const helperBin = join(plugins, 'agistack.cua', 'programs', target, `agistack-cua-helper${ext}`);
    assert.deepEqual(readFileSync(helperBin), stubBinary(target));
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

test('only trusted CUA releases use the desktop signing environment and publish signed outputs', (t) => {
  const workflow = name => readFileSync(join(import.meta.dirname, '../.github/workflows', name), 'utf8');
  const source = workflow('plugin-programs.yml');
  const [build, signing] = source.split('\n  sign-helpers:\n');
  assert.ok(signing, 'sign helpers in an isolated job');
  assert.doesNotMatch(build, /environment: desktop-release|secrets\.(APPLE|WINDOWS)_/);
  assert.match(build, /sign_helpers: .*inputs\.publish_helpers && github\.ref == 'refs\/heads\/main'/);
  assert.match(build, /github\.event_name != 'pull_request' && github\.event_name != 'pull_request_target'/);
  assert.match(build, /contains\(fromJSON\(steps\.choose\.outputs\.native_ids\), 'agistack\.cua'\)/);
  assert.match(build, /needs\.select\.outputs\.sign_helpers == 'true' && runner\.os != 'Linux' && 'unsigned-'/);
  assert.match(signing, /needs: \[select, compile\]/);
  assert.match(signing, /if: needs\.select\.outputs\.sign_helpers == 'true'/);
  assert.match(signing, /environment: desktop-release/);
  assert.match(signing, /name: unsigned-mcp-.*[\s\S]*macos\/sign-release.sh[\s\S]*windows\/sign-release.ps1[\s\S]*name: mcp-/);
  assert.match(workflow('plugin-market-index.yml'), /publish_helpers: .*github\.ref == 'refs\/heads\/main' && !inputs\.read_only/);
  assert.match(build, /publish_helpers:\n +description: .*\n +type: boolean\n +default: false/);
  assert.ok(build.includes("&& 'unsigned-' || '' }}mcp-${{ matrix.platform }}"));
  for (const name of ['ci.yml', 'plugin-build.yml', 'plugin-release.yml']) {
    assert.doesNotMatch(workflow(name), /publish_helpers: true|secrets\.(APPLE|WINDOWS)_/);
  }
  const { downloads, plugins } = makeFixture(t);
  const helper = PROGRAM_SPECS.filter(spec => spec.kind === 'helper');
  for (const target of TARGETS.filter(name => !name.startsWith('linux-'))) {
    assert.ok(signing.includes(target), target);
    const original = join(downloads, 'mcp-' + target);
    const pending = join(downloads, 'unsigned-mcp-' + target);
    renameSync(original, pending);
    assert.throws(() => assemblePrograms(downloads, plugins, helper), /ENOENT/);
    renameSync(pending, original);
  }
  assemblePrograms(downloads, plugins, helper);
});
