import assert from 'node:assert/strict';
import { generateKeyPairSync, sign as cryptoSign } from 'node:crypto';
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {
  MULTI_PLATFORM_TARGETS,
  affectedPluginsForFiles,
  resolvePluginGraph,
} from './dependency-graph.mjs';
import { createSyntheticWorkspace } from './fixtures.mjs';
import { computeAuthorizationContractFingerprint } from './contract-audit.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { DISPATCH_MODE, evaluatePublishDispatch } from './publish-dispatch.mjs';
import { buildReleaseStateFromLiveIndex, computeKeyId } from './release-state.mjs';
import { computePlanSha256 } from './version-planner.mjs';

const REPO_ROOT = path.resolve(import.meta.dirname, '../..');

function makeTestKeypair() {
  const { publicKey, privateKey } = generateKeyPairSync('ed25519');
  const spki = publicKey.export({ format: 'der', type: 'spki' });
  const rawPub = spki.subarray(spki.length - 32);
  const keyId = computeKeyId(rawPub);
  const pubB64 = rawPub.toString('base64');
  const signBytes = (payloadBytes) => Buffer.from(JSON.stringify({
    created_at_utc: '2026-12-28T00:00:00Z',
    key_id: keyId,
    public_key_ed25519: pubB64,
    signature: cryptoSign(null, payloadBytes, privateKey).toString('base64'),
  }));
  return { keyId, pubB64, signBytes };
}

function makeSyntheticV2(root, signerKeyId) {
  const inv = loadWorkspaceInventory(root);
  return {
    version: 2,
    schema_version: 2,
    title: 'Synthetic Market',
    generated_at: '2026-12-28T00:00:00Z',
    host_releases: [],
    packages: inv.allPlugins.map((plugin) => {
      const versions = plugin.origin === 'curated' ? [...plugin.exportedVersions].reverse() : [plugin.version];
      return {
        id: plugin.id,
        version: versions[0],
        versions: versions.map((ver, idx) => ({
          version: ver,
          sha256: idx === 0 ? 'a'.repeat(64) : 'b'.repeat(64),
          signer_key_id: signerKeyId,
          published_at: '2026-12-28T00:00:00Z',
          download_url: `https://github.com/s1366560/agi-stack/releases/download/${encodeURIComponent(`${plugin.id}@${ver}`)}/${plugin.id}-${ver}.agipkg`,
          prerelease: ver.includes('-'),
          contracts: {
            host_api: plugin.hostApiRange ?? '^0.2.0',
            schema_version: plugin.schemaVersion ?? '2.1',
          },
        })),
      };
    }),
  };
}

test('Pre-Flight Ruling 1: real agistack.opensky resolves uiCompanionProgram, 6 targets, and companion crate graph', () => {
  const inv = loadWorkspaceInventory(REPO_ROOT);
  const opensky = inv.byId.get('agistack.opensky');
  assert.ok(opensky, 'agistack.opensky must exist in workspace inventory');
  assert.equal(opensky.uiCompanionProgram, 'agistack-opensky-ui');
  const planPath = path.join(REPO_ROOT, 'market/release-plan.json');
  const planned = existsSync(planPath)
    ? JSON.parse(readFileSync(planPath, 'utf8')).items.find((item) => item.plugin_id === opensky.id)
    : null;
  const published = JSON.parse(readFileSync(path.join(REPO_ROOT, 'market/release-state.json'), 'utf8'));
  assert.equal(opensky.version, planned?.to_version ?? published.packages[opensky.id].latest_stable_version);
  assert.deepEqual(opensky.versionParityErrors, []);

  const graph = resolvePluginGraph(REPO_ROOT, inv);
  const node = graph.nodes.get('agistack.opensky');
  assert.ok(node, 'agistack.opensky must exist in resolved governance graph');
  assert.equal(node.uiCompanionProgram, 'agistack-opensky-ui');
  assert.deepEqual(node.targetVariants, [...MULTI_PLATFORM_TARGETS]);
  assert.ok(node.workspaceCrateDirs.includes('apps/opensky-ui'));
  assert.ok(node.workspaceCrateDirs.includes('crates/desktop-surface-protocol'));
  assert.equal(node.lockSubgraphComplete, true);
  assert.ok(node.watchedExactFiles.includes('scripts/plugin-programs.mjs'));
  assert.ok(node.watchedExactFiles.includes('.github/workflows/plugin-programs.yml'));

  assert.equal(
    affectedPluginsForFiles(graph, ['apps/opensky-ui/src/main.rs']).has('agistack.opensky'),
    true,
  );
  assert.equal(
    affectedPluginsForFiles(graph, ['crates/desktop-surface-protocol/src/lib.rs']).has('agistack.opensky'),
    true,
  );
  assert.equal(
    affectedPluginsForFiles(graph, ['plugins/agistack.opensky/programs/linux-x86_64/agistack-opensky-ui']).has('agistack.opensky'),
    true,
  );
  assert.equal(
    affectedPluginsForFiles(graph, ['scripts/plugin-programs.mjs']).has('agistack.opensky'),
    true,
  );
  assert.equal(
    affectedPluginsForFiles(graph, ['.github/workflows/plugin-programs.yml']).has('agistack.opensky'),
    true,
  );
});

test('publish-dispatch flags planned uiCompanionProgram release for 6-platform program build', (t) => {
  const fx = createSyntheticWorkspace(t, { agentVersion: '0.3.14', botVersion: '0.4.0' });
  const kp = makeTestKeypair();
  fx.write('market/trusted-publishers.json', JSON.stringify({ [kp.keyId]: kp.pubB64 }, null, 2));
  fx.write(
    'Cargo.toml',
    [
      '[workspace]',
      'members = [',
      '  "crates/plugin-abi",',
      '  "crates/plugin-sdk",',
      '  "crates/lsp",',
      '  "crates/desktop-surface-protocol",',
      '  "apps/lsp-mcp",',
      '  "apps/opensky-ui",',
      '  "plugins/agistack.agent-runtime/backend",',
      '  "plugins/agistack.bot/backend",',
      '  "plugins/agistack.lsp/backend",',
      '  "plugins/agistack.opensky/backend",',
      ']',
      '[workspace.package]',
      'version = "0.2.0"',
      '[profile.release]',
      'opt-level = "z"',
      'lto = true',
      'codegen-units = 1',
      'strip = true',
    ].join('\n'),
  );
  fx.write(
    'crates/desktop-surface-protocol/Cargo.toml',
    '[package]\nname = "agistack-desktop-surface-protocol"\nversion = "0.2.0"\n',
  );
  fx.write('crates/desktop-surface-protocol/src/lib.rs', 'pub const PROTO: u32 = 1;\n');
  fx.write(
    'apps/opensky-ui/Cargo.toml',
    '[package]\nname = "agistack-opensky-ui"\nversion = "0.2.0"\n[dependencies]\nagistack-desktop-surface-protocol = { path = "../../crates/desktop-surface-protocol" }\n',
  );
  fx.write('apps/opensky-ui/src/main.rs', 'fn main() {}\n');
  fx.write(
    'plugins/agistack.opensky/agistack-plugin.toml',
    [
      'schema_version = "2.1"',
      'id = "agistack.opensky"',
      'name = "Opensky"',
      'version = "0.1.0"',
      '[compatibility]',
      'host_api = "^0.2.0"',
      'platforms = ["desktop"]',
      '[runtime]',
      'kind = "wasm_module"',
      'parallel = true',
      'entry = "backend/plugin.wasm"',
      '[permissions]',
      'required = ["desktop:surface"]',
      '[ui.native_companion]',
      'program = "agistack-opensky-ui"',
    ].join('\n'),
  );
  fx.write(
    'plugins/agistack.opensky/backend/Cargo.toml',
    '[package]\nname = "agistack-opensky-plugin"\nversion = "0.1.0"\n[dependencies]\nagistack-plugin-sdk = { path = "../../../crates/plugin-sdk" }\n',
  );
  fx.write('plugins/agistack.opensky/backend/src/lib.rs', 'pub fn opensky() {}\n');

  const inv = loadWorkspaceInventory(fx.root);
  const graph = resolvePluginGraph(fx.root, inv);
  const liveV2 = makeSyntheticV2(fx.root, kp.keyId);
  const v2Bytes = Buffer.from(JSON.stringify(liveV2, null, 2));
  const v2SigBytes = kp.signBytes(v2Bytes);
  const initState = buildReleaseStateFromLiveIndex({
    repoRoot: fx.root,
    v2Bytes,
    v2SigBytes,
    requireSignature: true,
  });
  for (const [id, pkg] of Object.entries(initState.packages)) {
    const node = graph.nodes.get(id);
    if (node) {
      pkg.input_digest = node.inputDigest;
      pkg.content_digest = node.contentDigest;
    }
  }
  fx.write('market/release-state.json', `${JSON.stringify(initState, null, 2)}\n`);

  // Modify apps/opensky-ui and bump opensky to 0.1.1 in a simulated Release PR plan.
  fx.write('apps/opensky-ui/src/main.rs', 'fn main() { let _v = 2; }\n');
  fx.write(
    'plugins/agistack.opensky/agistack-plugin.toml',
    readFileSync(path.join(fx.root, 'plugins/agistack.opensky/agistack-plugin.toml'), 'utf8').replace(
      'version = "0.1.0"',
      'version = "0.1.1"',
    ),
  );
  fx.write(
    'plugins/agistack.opensky/backend/Cargo.toml',
    readFileSync(path.join(fx.root, 'plugins/agistack.opensky/backend/Cargo.toml'), 'utf8').replace(
      'version = "0.1.0"',
      'version = "0.1.1"',
    ),
  );
  const inv2 = loadWorkspaceInventory(fx.root);
  const graph2 = resolvePluginGraph(fx.root, inv2);
  const items = inv2.allPlugins.map((p) => {
    const n = graph2.nodes.get(p.id);
    if (p.id === 'agistack.opensky') {
      return {
        plugin_id: p.id,
        origin: p.origin,
        action: 'publish',
        from_version: '0.1.0',
        to_version: '0.1.1',
        bump: 'patch',
        prerelease: false,
        verdict: 'NEEDS_VERSION_BUMP',
        input_digest: n.inputDigest,
        content_digest: n.contentDigest,
      };
    }
    const reusedVersion = p.origin === 'curated' ? p.exportedVersions.at(-1) : p.version;
    return {
      plugin_id: p.id,
      origin: p.origin,
      action: 'reuse',
      from_version: reusedVersion,
      to_version: reusedVersion,
      bump: null,
      prerelease: false,
      verdict: 'REUSE_PUBLISHED',
      input_digest: n.inputDigest,
      content_digest: n.contentDigest,
    };
  });
  const planBody = {
    schema_version: 1,
    plan_id: 'plan-opensky-companion-test',
    status: 'READY',
    generated_at: '2026-12-28T00:00:00Z',
    items,
    blockers: [],
  };
  planBody.plan_sha256 = computePlanSha256(planBody);
  fx.write('market/release-plan.json', `${JSON.stringify(planBody, null, 2)}\n`);

  const disp = evaluatePublishDispatch({
    repoRoot: fx.root,
    v2Bytes,
    v2SigBytes,
    requireV2Signature: true,
  });
  assert.equal(disp.status, 'READY', JSON.stringify(disp.blockers));
  assert.equal(disp.mode, DISPATCH_MODE.EXECUTE_RELEASE_PLAN);
  assert.equal(disp.needs_mcp_build, true);
  assert.equal(disp.publish_targets.length, 1);
  assert.equal(disp.publish_targets[0].plugin_id, 'agistack.opensky');
  assert.equal(disp.publish_targets[0].is_mcp, true);
});

test('6-platform workflow and Electron packaging keep agistack-opensky-ui inside .agipkg only', () => {
  const programsWf = readFileSync(path.join(REPO_ROOT, '.github/workflows/plugin-programs.yml'), 'utf8');
  const platforms = [...programsWf.matchAll(/platform: ([\w-]+) \}/g)].map(m => m[1]);
  assert.deepEqual(platforms.sort(), [...MULTI_PLATFORM_TARGETS].sort());
  assert.match(programsWf, /PROGRAMS: \$\{\{ needs\.select\.outputs\.programs \}\}/);
  assert.match(programsWf, /for program in "\${programs\[@\]}"[\s\S]*?-p "\$program"[\s\S]*?cargo clippy .*-- -D warnings[\s\S]*?cargo build /);
  assert.match(programsWf, /agistack-opensky-ui/);
  assert.match(programsWf, /9437184/);
  assert.match(programsWf, /-C link-arg=\/Brepro/);
  assert.match(programsWf, /name: mcp-\$\{\{ matrix\.platform \}\}/);
  assert.match(programsWf, /path: \$\{\{ runner\.temp \}\}\/native-artifacts/);

  const marketWf = readFileSync(path.join(REPO_ROOT, '.github/workflows/plugin-market-index.yml'), 'utf8');
  assert.match(marketWf, /NATIVE_IDS: \$\{\{ needs\.programs\.outputs\.native_ids \}\}/);
  assert.match(marketWf, /node scripts\/plugin-programs\.mjs "\$RUNNER_TEMP\/mcp-artifacts" --plugins "\$NATIVE_IDS"/);
  assert.match(marketWf, /jq -r '\.\[\]' <<< "\$NATIVE_IDS"/);

  const electronBuilder = readFileSync(path.join(REPO_ROOT, 'apps/desktop/electron-builder.yml'), 'utf8');
  assert.doesNotMatch(electronBuilder, /agistack-opensky-ui/);
});

test('uiCompanionProgram triggers MULTI_PLATFORM_TARGETS and tracks companion crate closure', (t) => {
  const dir = mkdtempSync(path.join(tmpdir(), 'gov-companion-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const write = (rel, content) => {
    const full = path.join(dir, rel);
    mkdirSync(path.dirname(full), { recursive: true });
    writeFileSync(full, content);
  };
  write('rust-toolchain.toml', '[toolchain]\nchannel = "1.100.1"\n');
  write('.node-version', '26.15.1\n');
  write('market/trusted-publishers.json', JSON.stringify({ aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa: { public_key_ed25519: 'AAAA', label: 'Test' } }));
  write('Cargo.toml', '[workspace]\nmembers = ["crates/desktop-surface-protocol", "apps/opensky-ui", "plugins/agistack.synth-desktop/backend"]\n[workspace.package]\nversion = "0.2.0"\n');
  write('crates/desktop-surface-protocol/Cargo.toml', '[package]\nname = "agistack-desktop-surface-protocol"\nversion = "0.2.0"\n');
  write('crates/desktop-surface-protocol/src/lib.rs', 'pub const PROTO_V: u32 = 1;\n');
  write('apps/opensky-ui/Cargo.toml', '[package]\nname = "agistack-opensky-ui"\nversion = "0.2.0"\n[dependencies]\nagistack-desktop-surface-protocol = { path = "../../crates/desktop-surface-protocol" }\n');
  write('apps/opensky-ui/src/main.rs', 'fn main() {}\n');
  write('plugins/agistack.synth-desktop/agistack-plugin.toml', [
    'schema_version = "2.1"', 'id = "agistack.synth-desktop"', 'name = "Synth Desktop"', 'version = "0.1.0"',
    '[compatibility]', 'host_api = "^0.2.0"', 'platforms = ["desktop"]',
    '[runtime]', 'kind = "wasm_module"', 'parallel = true', 'entry = "backend/plugin.wasm"',
    '[permissions]', 'required = ["desktop:surface"]',
    '[ui.native_companion]', 'program = "agistack-opensky-ui"',
  ].join('\n'));
  write('plugins/agistack.synth-desktop/backend/Cargo.toml', '[package]\nname = "agistack-synth-desktop"\nversion = "0.1.0"\n');
  write('plugins/agistack.synth-desktop/backend/src/lib.rs', 'pub fn run() {}\n');

  const inv = loadWorkspaceInventory(dir);
  assert.equal(inv.byId.get('agistack.synth-desktop').uiCompanionProgram, 'agistack-opensky-ui');
  const graph = resolvePluginGraph(dir, inv);
  const node = graph.nodes.get('agistack.synth-desktop');
  assert.deepEqual(node.targetVariants, [...MULTI_PLATFORM_TARGETS]);
  assert.ok(node.workspaceCrateDirs.includes('apps/opensky-ui'));
  assert.ok(node.workspaceCrateDirs.includes('crates/desktop-surface-protocol'));
  assert.equal(affectedPluginsForFiles(graph, ['apps/opensky-ui/src/main.rs']).has('agistack.synth-desktop'), true);
  assert.equal(affectedPluginsForFiles(graph, ['crates/desktop-surface-protocol/src/lib.rs']).has('agistack.synth-desktop'), true);
  assert.equal(affectedPluginsForFiles(graph, ['plugins/agistack.synth-desktop/programs/linux-x86_64/agistack-opensky-ui']).has('agistack.synth-desktop'), true);
});

test('CUA native helper tracks all platform sources and keeps its service identity independent of architecture', () => {
  const inventory = loadWorkspaceInventory(REPO_ROOT);
  const cua = inventory.byId.get('agistack.cua');
  assert.equal(cua.desktopHelperProgram, 'agistack-cua-helper');
  assert.equal(cua.uiCompanionProgram, null);
  const packaged = structuredClone(cua.manifest);
  packaged.runtime.desktop_helper.program_variants = {
    'linux-x86_64': {chunks:1, size:32, sha256:'a'.repeat(64)},
  };
  assert.equal(computeAuthorizationContractFingerprint(packaged), cua.contractFingerprint);
  packaged.runtime.desktop_helper.program = 'substituted';
  assert.notEqual(computeAuthorizationContractFingerprint(packaged), cua.contractFingerprint);
  const graph = resolvePluginGraph(REPO_ROOT, inventory);
  const node = graph.nodes.get(cua.id);
  assert.deepEqual(node.targetVariants, [...MULTI_PLATFORM_TARGETS]);
  assert.ok(node.workspaceCrateDirs.includes('apps/cua-helper/linux'));
  for (const file of ['macos/Server.swift', 'macos/sign-release.sh', 'windows/Program.cs', 'windows/build.ps1', 'linux/src/lib.rs']) {
    assert.deepEqual([...affectedPluginsForFiles(graph, ['apps/cua-helper/' + file]).keys()], [cua.id]);
  }
  assert.ok(affectedPluginsForFiles(graph, [cua.dir + '/programs/linux-x86_64/agistack-cua-helper']).has(cua.id));
});
