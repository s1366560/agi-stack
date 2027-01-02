import assert from 'node:assert/strict';
import path from 'node:path';
import test from 'node:test';
import { createSyntheticWorkspace, TRUSTED_KEY_ID } from './fixtures.mjs';
import { publishGithubBatch } from './github-release.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';

function fakeGithub(t) {
  const fx = createSyntheticWorkspace(t);
  const inventory = loadWorkspaceInventory(fx.root);
  const targets = ['agistack.bot', 'agistack.lsp'].map((id) => {
    const version = id.endsWith('bot') ? '0.3.7-beta.1' : '0.3.7';
    return { plugin_id: id, version, tag: `${id}@${version}`, pkg_file: `${id}-${version}.agipkg` };
  });
  const metadata = (target) => ({
    tag_name: target.tag, draft: false, prerelease: target.version.includes('-'),
    assets: [{ name: target.pkg_file, state: 'uploaded' }],
  });
  const remote = new Map();
  const creates = [];
  const verified = [];
  const sha = 'c'.repeat(40);
  const faults = {};
  const execute = (file, args) => {
    if (file === 'gh') {
      if (args[0] === 'api') {
        if (faults.list) throw new Error('listing failed');
        return JSON.stringify([[...remote.values()]]);
      }
      if (args[1] === 'download') return '';
      assert.equal(args[1], 'create');
      const target = targets.find((t) => t.tag === args[2]);
      assert.equal(args[args.indexOf('--target') + 1], sha);
      assert.equal(args.includes('--prerelease'), target.version.includes('-'));
      assert.equal(remote.has(target.tag), false);
      creates.push(target.tag);
      if (!faults.hidden) remote.set(target.tag, metadata(target));
      if (faults.lost) throw new Error('connection reset');
      return '';
    }
    if (args[1] === 'verify') {
      assert.ok(args.includes('--same-payload-as'));
      verified.push(path.basename(args[2]));
      return '';
    }
    assert.equal(args[1], 'payload-digest');
    assert.ok(args.includes('--trusted-keys'));
    const item = targets.find((t) => t.pkg_file === path.basename(args[2]));
    return JSON.stringify({
      ...item, signer_key_id: TRUSTED_KEY_ID, trusted: true, checksums_sha256: '1'.repeat(64),
      program_variants: { 'agistack-lsp-mcp': faults.partial ? ['linux-x86_64'] : faults.targets ?? fx.MULTI_PLATFORM_TARGETS },
    });
  };
  return { remote, targets, creates, verified, metadata, inventory, faults, run: () => publishGithubBatch({
    dispatch: { status: 'READY', publish_targets: targets },
    scratch: path.join(fx.root, 'readback'), dist: path.join(fx.root, 'dist'),
    inventory, execute, githubSha: sha, repo: 'test/fixture',
    preflight({ pending }) {
      if (faults.catalog) {
        assert.deepEqual(pending.map(item => item.tag), targets.map(item => item.tag));
        throw new Error('prospective catalog rejected');
      }
    },
  }) };
}

test('GitHub adapter waits for verified read-back and recovers lost receipts without extra writes', (t) => {
  const service = fakeGithub(t);
  service.faults.lost = true;
  service.run();
  service.run();
  assert.deepEqual(service.creates, service.targets.map((item) => item.tag));
  assert.ok(service.targets.every((item) => service.verified.includes(item.pkg_file)));
});

test('GitHub adapter never treats a listing failure, draft or incomplete release as permission to create', (t) => {
  const service = fakeGithub(t);
  const target = service.targets[1];
  service.faults.list = true;
  assert.throws(service.run, /listing failed/);
  service.faults.list = false;
  service.remote.set(target.tag, { ...service.metadata(target), draft: true });
  assert.throws(service.run, /draft/);
  service.remote.set(target.tag, { ...service.metadata(target), assets: [] });
  assert.throws(service.run, /missing required assets/);
  service.faults.partial = true;
  assert.throws(service.run, /Missing native target/);
  assert.equal(service.creates.length, 0);
});

test('GitHub adapter blocks index generation if a successful create cannot be verified', (t) => {
  const service = fakeGithub(t);
  service.faults.hidden = true;
  assert.throws(service.run, /unavailable on read-back/);
});

test('publisher requires exactly the Linux pair for restricted MCP and still checks every signed variant', (t) => {
  const service = fakeGithub(t);
  const pkg = service.inventory.byId.get('agistack.lsp');
  pkg.manifest.schema_version = '3.0';
  service.faults.partial = true;
  assert.throws(service.run, /Missing native target/);
  service.faults.partial = false;
  assert.throws(service.run, /Missing native target/);
  assert.deepEqual(service.creates, []);
  service.faults.targets = ['linux-x86_64', 'linux-aarch64'];
  service.run();
  assert.deepEqual(service.creates, service.targets.map((item) => item.tag));
});

test('the complete prospective catalog must pass before any remote create', t => {
  const service = fakeGithub(t);
  service.faults.catalog = true;
  assert.throws(service.run, /prospective catalog rejected/);
  assert.deepEqual(service.creates, []);
});
