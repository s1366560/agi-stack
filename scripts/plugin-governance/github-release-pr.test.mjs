import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { generateKeyPairSync, sign } from 'node:crypto';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';
import { archiveFixtureArgs, createSyntheticWorkspace } from './fixtures.mjs';
import { createGithubPrClient, runReleasePr } from './github-release-pr.mjs';
import { computeKeyId } from './release-state.mjs';

const cli = fileURLToPath(new URL('./cli.mjs', import.meta.url));
const bot = 'agistack.bot';
const agent = 'agistack.agent-runtime';
const repo = 's1366560/agi-stack';

function fixture(t) {
  const ws = createSyntheticWorkspace(t, { includeCurated: false });
  const git = (...args) => execFileSync('git', args, { cwd: ws.root, encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'] }).trim();
  const { publicKey, privateKey } = generateKeyPairSync('ed25519');
  const key = publicKey.export({ format: 'der', type: 'spki' }).subarray(-32);
  const keyId = computeKeyId(key);
  const publicKeyText = key.toString('base64');
  ws.write('market/trusted-publishers.json', JSON.stringify({ [keyId]: { public_key_ed25519: publicKeyText } }));
  const state = ws.buildBaseline();
  state.trusted_publisher_key_id = keyId;
  const packages = Object.entries(state.packages).map(([id, entry]) => {
    entry.archive_sha256 = 'a'.repeat(64);
    entry.signer_key_id = keyId;
    entry.release_tag = id + '@' + entry.latest_stable_version;
    const version = entry.latest_stable_version;
    const contracts = { host_api: entry.host_api, schema_version: entry.schema_version, runtime_execution: 'in_process' };
    return { id, version, versions: [{ version, sha256: entry.archive_sha256, signer_key_id: keyId, contracts }] };
  });
  function signed() {
    const index = Buffer.from(JSON.stringify({ version: 2, packages }));
    return { index, sig: Buffer.from(JSON.stringify({
      key_id: keyId, public_key_ed25519: publicKeyText, created_at_utc: '2026-12-25T07:00:00Z',
      signature: sign(null, index, privateKey).toString('base64'),
    })) };
  }
  ws.write('market/release-state.json', JSON.stringify(state));
  ws.write('market/host-compatibility.json', JSON.stringify({ schema_version: 1, host_releases: [] }));
  ws.write('apps/desktop/update-trusted-keys.json', '{}');
  ws.write('plugins/' + bot + '/backend/src/lib.rs', 'pub fn run_bot() -> u32 { 2 }');
  ws.write('plugins/' + agent + '/backend/src/lib.rs', 'pub fn run_agent() -> u32 { 2 }');
  ws.writeChangeset('mixed.json', {
    schema_version: 1, id: 'mixed', summary: 'Scoped changes',
    changes: [{ plugin_id: bot, bump: 'patch' }, { plugin_id: agent, bump: 'patch', release_group: 'group' }],
  });
  const args = archiveFixtureArgs(ws, state);
  const opts = Object.fromEntries(Array.from({ length: args.length / 2 }, (_, i) =>
    [args[i * 2].slice(2), args[i * 2 + 1]]));
  ws.write('.gitignore', 'target/\n');
  git('init', '--initial-branch=main');
  git('config', 'user.name', 'Test');
  git('config', 'user.email', 'test@example.com');
  git('add', '-A');
  git('commit', '-m', 'test(plugins): change inputs');
  git('init', '--bare', 'target/origin.git');
  git('remote', 'add', 'origin', join(ws.root, 'target/origin.git'));
  git('push', 'origin', 'main');
  const rows = [];
  function api(endpoint, method, body) {
    if (method === 'POST') {
      assert.equal(endpoint, 'repos/' + repo + '/pulls');
      const number = rows.length + 1;
      const row = {
        number, state: 'open', html_url: 'https://github.com/' + repo + '/pull/' + number,
        base: { ref: body.base }, head: { repo: { full_name: repo }, ref: body.head,
          sha: git('rev-parse', 'origin/' + body.head) },
      };
      rows.push(row);
      return row;
    }
    if (method === 'PATCH') {
      const row = rows.find(pr => endpoint.endsWith('/' + pr.number));
      assert.deepEqual(body, { state: 'closed' });
      row.state = body.state;
      return row;
    }
    if (endpoint.includes('?state=all')) return rows;
    return rows.find(pr => endpoint.endsWith('/' + pr.number));
  }
  const execute = (...options) => execFileSync(process.execPath,
    [cli, 'release-pr', '--root', ws.root, ...args, ...options], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] });
  const write = (override = {}, fetchCatalog = signed) => runReleasePr(ws.root,
    { ...opts, write: true, plugin: bot, ...override }, {
      fetchCatalog, fetchClients: () => assert.fail('unexpected Desktop feed fetch'), createClient: () => createGithubPrClient(ws.root, { api, checkOrigin: () => {} }),
    });
  return { ws, git, rows, execute, write, packages, signed };
}

test('release-pr previews a single plugin or group without GitHub or any mutation', t => {
  const { git, execute } = fixture(t);
  for (const [selector, id] of [[['--plugin', bot], bot], [['--dry-run', '--release-group', 'group'], agent]]) {
    const result = JSON.parse(execute(...selector));
    assert.equal(result.action, 'DRY_RUN_CREATE_PR');
    assert.deepEqual(result.plan.scope.plugin_ids, [id]);
    assert.equal(result.plan.summary.publish, 1);
  }
  assert.equal(git('branch', '--list', 'release/plugins/*'), '');
  assert.equal(git('status', '--porcelain'), '');
  assert.throws(() => execute(), /--plugin.*--release-group/);
  assert.throws(() => execute('--plugin', bot, '--write', '--dry-run'), /--write/);
  assert.throws(() => execute('--plugin', bot, '--only', agent), /--only/);
  assert.throws(() => execute('--plugin', bot, '--plugin=' + agent), /Duplicate.*--plugin/);
  assert.throws(() => execute('--plugin', bot, '--write'), /origin/);
});

test('release-pr writes a verified branch once, refusing to supersede other scopes or trust stale local refs', async t => {
  const { ws, git, rows, write } = fixture(t);
  const created = await write();
  assert.equal(created.action, 'CREATED_PR', JSON.stringify(created));
  assert.equal(created.pr.url, 'https://github.com/' + repo + '/pull/1');
  assert.equal(git('branch', '--show-current'), 'main');
  const remaining = JSON.parse(git('show', created.branch + ':.changesets/mixed.json'));
  assert.deepEqual(remaining.changes.map(c => c.plugin_id), [agent]);
  git('branch', '-f', created.branch, 'main');
  assert.equal((await write()).action, 'NOOP_EXISTING_PR');
  const conflict = await write({ plugin: undefined, 'release-group': 'group' });
  assert.equal(conflict.reason, 'BLOCK_RELEASE_PR_PENDING');
  assert.equal(rows.length, 1);
  ws.write('plugins/' + bot + '/backend/src/lib.rs', 'pub fn run_bot() -> u32 { 3 }');
  git('commit', '-am', 'fix(plugins): another change');
  await assert.rejects(write(), /origin.*main/);
  git('push', 'origin', 'main');
  assert.equal((await write()).action, 'CREATED_PR');
  assert.deepEqual(rows.map(r => r.state), ['closed', 'open']);
});

test('release-pr rejects invalid signatures, unreconciled versions and unofficial remotes before push', async t => {
  const { ws, git, rows, write, packages, signed } = fixture(t);
  ws.write('dirty', 'uncommitted');
  await assert.rejects(write({}, () => assert.fail('must not fetch before checking the worktree')), /dirty/);
  git('add', 'dirty');
  git('commit', '-m', 'test(plugins): resolve dirty worktree');
  git('push', 'origin', 'main');
  const broken = signed();
  broken.index = Buffer.from('{}');
  await assert.rejects(write({}, () => broken), /BLOCK_INVALID_INDEX_SIGNATURE/);
  packages[0].versions.push({ ...packages[0].versions[0], version: '9.0.0' });
  await assert.rejects(write(), /release-state/);
  assert.throws(() => createGithubPrClient(ws.root), /origin/);
  assert.equal(rows.length, 0);
  assert.equal(git('branch', '--list', 'release/plugins/*'), '');
});

test('release-pr waits for a signed supporting Desktop before creating a compatibility upgrade PR', async t => {
  const { ws, git, write, rows } = fixture(t);
  const manifest = 'plugins/' + bot + '/agistack-plugin.toml';
  ws.write(manifest, git('show', 'HEAD:' + manifest).replace(
    '[compatibility]', '[compatibility]\nrequired_capabilities = ["host_port:restricted_stdio"]'));
  git('commit', '-am', 'feat(plugins): require a new host capability');
  git('push', 'origin', 'main');
  ws.write('target/no-clients.json', '[]');
  const result = await write({ 'client-releases': 'target/no-clients.json' });
  assert.equal(result.action, 'DEFERRED_WAITING_FOR_CLIENT');
  assert.equal(result.plan.items.find(p => p.plugin_id === bot).requires_client_first, true);
  assert.equal(rows.length, 0);
  assert.equal(git('branch', '--list', 'release/plugins/*'), '');
});

test('release-pr checks the actual publisher gate on the proposed versions before pushing', async t => {
  const { ws, git, write, rows } = fixture(t);
  ws.write('market/host-compatibility.json', JSON.stringify({
    schema_version: 1, host_releases: [{ id: 'desktop-0.2.0', channel: 'stable', host_version: '0.2.0',
      client_version: '0.2.0', host_api: '0.2.0', max_schema_version: '2.0', service_contracts: {} },
    { id: 'desktop-0.3.0', channel: 'stable', host_version: '0.3.0', client_version: '0.3.0',
      host_api: '0.2.0', max_schema_version: '2.2', service_contracts: {} }],
    legacy_v1_caps: { [bot]: '0.3.6' },
  }));
  git('commit', '-am', 'test(plugins): require a supporting Desktop receipt');
  git('push', 'origin', 'main');
  ws.write('target/no-clients.json', '[]');
  const result = await write({ 'client-releases': 'target/no-clients.json' });
  assert.equal(result.action, 'BLOCKED');
  assert.equal(result.reason, 'BLOCK_PUBLISHER_GATE');
  assert.ok(result.blockers.some(b => b.code === 'BLOCK_CLIENT_NOT_RELEASED' && b.plugin_id === bot));
  assert.equal(rows.length, 0);
  assert.equal(git('branch', '--list', 'release/plugins/*'), '');
});

test('release-pr aborts if a candidate changes during the live preflight', async t => {
  const { ws, git, write, rows, signed } = fixture(t);
  const result = await write({}, () => {
    const file = 'target/candidates/' + bot + '-0.3.6.agipkg';
    const candidate = JSON.parse(readFileSync(join(ws.root, file), 'utf8'));
    ws.write(file, JSON.stringify({ ...candidate, checksums_sha256: 'c'.repeat(64) }));
    return signed();
  });
  assert.equal(result.reason, 'BLOCK_RELEASE_PLAN_CHANGED');
  assert.equal(rows.length, 0);
  assert.equal(git('branch', '--list', 'release/plugins/*'), '');
});
