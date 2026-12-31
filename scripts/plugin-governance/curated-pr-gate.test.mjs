// Regression tests for curated package Layer-1 scoping and PENDING_CURATED_VERIFY
// gating in PR precheck vs formal release planning.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { VERDICT, detectChanges } from './change-detector.mjs';
import { loadChangesets } from './changesets.mjs';
import { affectedPluginsForFiles, resolvePluginGraph } from './dependency-graph.mjs';
import { TRUSTED_KEY_ID } from './fixtures.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { evaluatePrGovernanceGate } from './pr-gate.mjs';
import { buildReleasePlan } from './version-planner.mjs';

function git(cwd, args) {
  return execFileSync('git', args, {
    cwd,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  }).trim();
}

function writeFiles(root, files) {
  for (const [rel, content] of Object.entries(files)) {
    const abs = path.join(root, rel);
    mkdirSync(path.dirname(abs), { recursive: true });
    writeFileSync(abs, content);
  }
}

function createCuratedGitRepo(t) {
  const root = mkdtempSync(path.join(tmpdir(), 'agistack-curated-gate-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const releaseState = {
    schema_version: 1,
    baseline_mode: 'stage4b_bootstrap',
    last_release_source_sha: null,
    generated_from_index_at: '2026-12-25T00:00:00Z',
    live_index_sha256: 'a'.repeat(64),
    trusted_publisher_key_id: TRUSTED_KEY_ID,
    packages: {
      'agistack.alpha': {
        kind: 'official',
        latest_stable_version: '0.3.0',
        latest_prerelease_version: null,
        exported_versions: ['0.3.0'],
        source_sha: null,
        published_at: '2026-12-20T00:00:00Z',
        schema_version: '2.1',
        input_digest: null,
        content_digest: null,
        checksums_sha256: null,
        archive_sha256: 'b'.repeat(64),
        signer_key_id: TRUSTED_KEY_ID,
        trusted: true,
        corrupted: false,
        release_tag: 'agistack.alpha@0.3.0',
        host_api: '^0.2.0',
      },
      'agistack-plugin-json-tools': {
        kind: 'curated',
        latest_stable_version: '2.0.1',
        latest_prerelease_version: null,
        exported_versions: ['2.0.0', '2.0.1'],
        source_sha: null,
        published_at: '2026-12-20T00:00:00Z',
        schema_version: '2.0',
        input_digest: null,
        content_digest: null,
        checksums_sha256: null,
        archive_sha256: 'c'.repeat(64),
        version_digests: { '2.0.0': 'd'.repeat(64), '2.0.1': 'c'.repeat(64) },
        signer_key_id: TRUSTED_KEY_ID,
        trusted: true,
        corrupted: false,
        release_tag: 'agistack-plugin-json-tools@2.0.1',
        host_api: '^0.2.0',
      },
    },
  };

  writeFiles(root, {
    'rust-toolchain.toml': '[toolchain]\nchannel = "1.100.1"\n',
    '.node-version': '26.15.1\n',
    'market/trusted-publishers.json': JSON.stringify({
      [TRUSTED_KEY_ID]: { public_key_ed25519: '7iEaAj88ZEoy18luPOgHtC/h2oEBbJ5/L4xynjxlCvo=', label: 'Official Test' },
    }, null, 2),
    'market/release-state.json': `${JSON.stringify(releaseState, null, 2)}\n`,
    'Cargo.toml': [
      '[workspace]',
      'members = ["crates/plugin-abi", "crates/ptc-wasm", "plugins/agistack.alpha/backend"]',
      '[workspace.package]',
      'version = "0.2.0"',
      'rust-version = "1.100.1"',
      '[profile.release]',
      'opt-level = "z"',
    ].join('\n'),
    'crates/plugin-abi/Cargo.toml': '[package]\nname = "agistack-plugin-abi"\nversion = "0.2.0"\n',
    'crates/plugin-abi/src/manifest/ui.rs': 'pub struct PluginUiSpec { pub views: Vec<String> }\n',
    'crates/ptc-wasm/Cargo.toml': '[package]\nname = "agistack-ptc-wasm"\nversion = "0.2.0"\n',
    'crates/ptc-wasm/src/lib.rs': 'pub mod ptc;\npub mod wasm_module;\n',
    'crates/ptc-wasm/src/ptc.rs': 'pub fn compile_js() -> u32 { 1 }\n',
    'crates/ptc-wasm/src/host_bridge.rs': 'pub fn bridge() {}\n',
    'crates/ptc-wasm/src/wasm_module/instance.rs': 'pub fn instantiate() -> u32 { 1 }\n',
    'crates/plugins/src/builtin_catalog.rs': [
      'fn demo() -> CuratedPluginEntry {',
      '    CuratedPluginEntry {',
      '        id: "agistack-plugin-json-tools".into(),',
      '        name: "JSON Tools".into(),',
      '        version: "2.0.0".into(),',
      '        kind: PluginRuntimeKind::WasmJs,',
      '        engine_range: "^0.2.0".into(),',
      '    }',
      '}',
    ].join('\n'),
    'crates/plugins/examples/export_curated.rs': 'if entry.version == "2.0.0" { let v = "2.0.1"; }\n',
    'plugins/agistack.alpha/agistack-plugin.toml': [
      'schema_version = "2.1"',
      'id = "agistack.alpha"',
      'name = "Alpha"',
      'version = "0.3.0"',
      '[compatibility]',
      'host_api = "^0.2.0"',
      '[runtime]',
      'kind = "wasm_module"',
      'parallel = true',
      'entry = "backend/plugin.wasm"',
    ].join('\n'),
    'plugins/agistack.alpha/backend/Cargo.toml': [
      '[package]',
      'name = "agistack-alpha"',
      'version = "0.3.0"',
      '[dependencies]',
      'agistack-plugin-abi = { path = "../../../crates/plugin-abi" }',
    ].join('\n'),
    'plugins/agistack.alpha/backend/src/lib.rs': 'pub fn run() -> u32 { 1 }\n',
    'Cargo.lock': [
      'version = 4',
      '[[package]]',
      'name = "agistack-alpha"',
      'version = "0.3.0"',
      'dependencies = ["agistack-plugin-abi"]',
      '[[package]]',
      'name = "agistack-plugin-abi"',
      'version = "0.2.0"',
    ].join('\n'),
  });

  git(root, ['init', '-q']);
  git(root, ['config', 'user.email', 'test@agistack.invalid']);
  git(root, ['config', 'user.name', 'Test User']);
  git(root, ['add', '-A']);
  git(root, ['commit', '-q', '-m', 'base']);
  const baseOid = git(root, ['rev-parse', 'HEAD']);
  return { root, baseOid, releaseState };
}

test('unrelated ptc-wasm wasm_module edits and Cargo.toml workspace member additions do not flag curated plugins', (t) => {
  const { root, baseOid } = createCuratedGitRepo(t);

  writeFiles(root, {
    'crates/ptc-wasm/src/wasm_module/instance.rs': 'pub fn instantiate() -> u32 { 2 }\n',
    'Cargo.toml': [
      '[workspace]',
      'members = ["crates/plugin-abi", "crates/ptc-wasm", "plugins/agistack.alpha/backend", "apps/extra-helper"]',
      '[workspace.package]',
      'version = "0.2.0"',
      'rust-version = "1.100.1"',
      '[profile.release]',
      'opt-level = "z"',
    ].join('\n'),
  });

  const inv = loadWorkspaceInventory(root);
  const graph = resolvePluginGraph(root, inv);
  const impacts = affectedPluginsForFiles(
    graph,
    ['crates/ptc-wasm/src/wasm_module/instance.rs', 'Cargo.toml'],
    { baseRef: baseOid },
  );
  assert.equal(impacts.has('agistack-plugin-json-tools'), false);

  // Without baseRef, Cargo.toml must still fail closed and flag curated plugins.
  const noRefImpacts = affectedPluginsForFiles(graph, ['Cargo.toml']);
  assert.deepEqual(
    noRefImpacts.get('agistack-plugin-json-tools'),
    ['curated_input:Cargo.toml(workspace_api_version)'],
  );

  const gate = evaluatePrGovernanceGate({ repoRoot: root, baseRef: baseOid, mode: 'strict' });
  assert.equal(gate.status, 'PR_GOVERNANCE_OK');
  assert.deepEqual(gate.blockers, []);
  assert.equal(gate.affected_plugins.includes('agistack-plugin-json-tools'), false);
});

test('direct curated edits (builtin_catalog.rs, ptc.rs, workspace.package.version) still hard-block with BLOCK_FROZEN_CURATED_DRIFT', (t) => {
  const cases = [
    {
      name: 'builtin_catalog.rs',
      edits: {
        'crates/plugins/src/builtin_catalog.rs': [
          'fn demo() -> CuratedPluginEntry {',
          '    CuratedPluginEntry {',
          '        id: "agistack-plugin-json-tools".into(),',
          '        name: "JSON Tools Mutated".into(),',
          '        version: "2.0.0".into(),',
          '        kind: PluginRuntimeKind::WasmJs,',
          '        engine_range: "^0.2.0".into(),',
          '    }',
          '}',
        ].join('\n'),
      },
    },
    {
      name: 'crates/ptc-wasm/src/ptc.rs',
      edits: {
        'crates/ptc-wasm/src/ptc.rs': 'pub fn compile_js() -> u32 { 99 }\n',
      },
    },
    {
      name: 'Cargo.toml [workspace.package].version',
      edits: {
        'Cargo.toml': [
          '[workspace]',
          'members = ["crates/plugin-abi", "crates/ptc-wasm", "plugins/agistack.alpha/backend"]',
          '[workspace.package]',
          'version = "0.2.1"',
          'rust-version = "1.100.1"',
          '[profile.release]',
          'opt-level = "z"',
        ].join('\n'),
      },
    },
  ];

  for (const tc of cases) {
    const { root, baseOid } = createCuratedGitRepo(t);
    writeFiles(root, {
      // Also touch a shared global manifest file to confirm mixed global + direct curated STILL hard-blocks.
      'crates/plugin-abi/src/manifest/ui.rs': 'pub struct PluginUiSpec { pub views: Vec<String>, pub opt: Option<String> }\n',
      ...tc.edits,
    });
    const gate = evaluatePrGovernanceGate({ repoRoot: root, baseRef: baseOid, mode: 'strict' });
    assert.equal(gate.status, 'BLOCKED', `expected ${tc.name} to block pr-gate`);
    assert.ok(
      gate.blockers.some(
        (b) => b.code === VERDICT.BLOCK_FROZEN_CURATED_DRIFT && b.plugin_id === 'agistack-plugin-json-tools',
      ),
      `expected BLOCK_FROZEN_CURATED_DRIFT for ${tc.name}, got ${JSON.stringify(gate.blockers)}`,
    );
  }
});

test('additive plugin-abi manifest ui.rs change warns PENDING_CURATED_VERIFY in pr-gate but blocks formal plan without Layer-2 probe', (t) => {
  const { root, baseOid, releaseState } = createCuratedGitRepo(t);
  writeFiles(root, {
    'crates/plugin-abi/src/manifest/ui.rs': 'pub struct PluginUiSpec { pub views: Vec<String>, pub native_companion: Option<String> }\n',
  });

  // 1) PR gate passes with PENDING_CURATED_VERIFY warning (no blockers).
  const gate = evaluatePrGovernanceGate({ repoRoot: root, baseRef: baseOid, mode: 'strict' });
  assert.equal(gate.status, 'PR_GOVERNANCE_OK', `expected PR_GOVERNANCE_OK, got ${JSON.stringify(gate.blockers)}`);
  assert.deepEqual(gate.blockers, []);
  assert.ok(
    gate.warnings.some(
      (w) => w.code === VERDICT.PENDING_CURATED_VERIFY && w.plugin_id === 'agistack-plugin-json-tools',
    ),
    `expected PENDING_CURATED_VERIFY warning, got ${JSON.stringify(gate.warnings)}`,
  );

  // 2) Formal release plan without Layer-2 probe STILL hard-blocks curated drift.
  const inventory = loadWorkspaceInventory(root);
  const graph = resolvePluginGraph(root, inventory);
  const changesets = loadChangesets(root, { knownPluginIds: new Set(inventory.byId.keys()) });
  const impact = affectedPluginsForFiles(graph, ['crates/plugin-abi/src/manifest/ui.rs'], { baseRef: baseOid });
  const formalDetections = detectChanges({
    inventory,
    graph,
    baseline: releaseState,
    changesets,
    changedFilesImpact: impact,
    mode: 'plan',
  });
  const formalPlan = buildReleasePlan({
    inventory,
    graph,
    baseline: releaseState,
    changesets,
    detections: formalDetections,
    mode: 'plan',
  });
  assert.equal(formalPlan.status, 'BLOCKED');
  assert.ok(
    formalPlan.blockers.some(
      (b) => b.code === VERDICT.BLOCK_FROZEN_CURATED_DRIFT && b.plugin_id === 'agistack-plugin-json-tools',
    ),
    `expected formal plan without Layer-2 probe to hard-block, got ${JSON.stringify(formalPlan.blockers)}`,
  );

  // 3) Formal release plan WITH Layer-2 probe confirming unchanged curated payload reuses cleanly.
  const probedDetections = detectChanges({
    inventory,
    graph,
    baseline: releaseState,
    changesets,
    changedFilesImpact: impact,
    mode: 'plan',
    payloadProbe: (plugin, node, base) => ({
      status: 'ok',
      verifiedVariants: node.targetVariants,
      changedVariants: plugin.origin === 'curated' ? [] : ['portable'],
      checksumsSha256: base.checksums_sha256,
      signerKeyId: TRUSTED_KEY_ID,
    }),
  });
  assert.equal(probedDetections.get('agistack-plugin-json-tools').verdict, VERDICT.REUSE_NOOP_DIFF);
});
