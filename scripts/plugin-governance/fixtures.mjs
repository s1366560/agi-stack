// Reusable synthetic workspace fixtures for offline governance TDD & acceptance tests.
import { LINUX_TARGETS, restrictedMcp } from './restricted-mcp.mjs';
import { createHash } from 'node:crypto';
import { chmodSync, mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import { AUTOMATIONS, COMPONENTS } from './automation-bundle.mjs';
import { FAMILY_TABLE } from './products.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { MULTI_PLATFORM_TARGETS, resolvePluginGraph } from './dependency-graph.mjs';
import { isPrerelease, maxSemver } from './semver.mjs';

export const TRUSTED_KEY_ID = '59bd41e38fbcfd96a988853575e5a3e8';
export const UNTRUSTED_KEY_ID = 'deadbeefdeadbeefdeadbeefdeadbeef';

function sha256(str) {
  return createHash('sha256').update(str).digest('hex');
}

export function createSyntheticWorkspace(t, opts = {}) {
  const root = mkdtempSync(path.join(tmpdir(), 'agistack-gov-fixture-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));

  const write = (rel, content) => {
    const full = path.join(root, rel);
    mkdirSync(path.dirname(full), { recursive: true });
    writeFileSync(full, content);
  };

  if (opts.automations) {
    const family = JSON.stringify([AUTOMATIONS, ...COMPONENTS]);
    write(FAMILY_TABLE, `pub const PLUGIN_FAMILIES: &[&[&str]] = &[&${family}];\n`);
  }

  const rustChannel = opts.rustChannel ?? '1.100.1';
  const nodeVersion = opts.nodeVersion ?? '26.15.1';
  const hostApiVersion = opts.hostApiVersion ?? '0.2.0';
  const agentVersion = opts.agentVersion ?? '0.3.13';
  const botVersion = opts.botVersion ?? '0.3.6';
  const lspVersion = opts.lspVersion ?? '0.3.6';
  const botDepRange = opts.botDepRange ?? null;
  const includeCurated = opts.includeCurated ?? true;

  write('rust-toolchain.toml', `[toolchain]\nchannel = "${rustChannel}"\n`);
  write('.node-version', `${nodeVersion}\n`);
  write('market/trusted-publishers.json', JSON.stringify({
    [TRUSTED_KEY_ID]: { public_key_ed25519: '7iEaAj88ZEoy18luPOgHtC/h2oEBbJ5/L4xynjxlCvo=', label: 'Official Test' },
  }, null, 2));

  write('Cargo.toml', [
    '[workspace]',
    'members = [',
    '  "crates/plugin-abi",',
    '  "crates/plugin-sdk",',
    '  "crates/core",',
    '  "crates/lsp",',
    '  "apps/lsp-mcp",',
    '  "apps/operator",',
    '  "plugins/agistack.agent-runtime/backend",',
    '  "plugins/agistack.bot/backend",',
    '  "plugins/agistack.lsp/backend",',
    ']',
    '[workspace.package]',
    `version = "${hostApiVersion}"`,
    `rust-version = "${rustChannel}"`,
    '[profile.release]',
    'opt-level = "z"',
  ].join('\n'));

  write('crates/plugin-abi/Cargo.toml', '[package]\nname = "agistack-plugin-abi"\nversion = "0.2.0"\n[dependencies]\nserde = "1"\n');
  write('crates/plugin-abi/src/lib.rs', 'pub const ABI_VER: u32 = 1;\n');
  write('crates/plugin-sdk/Cargo.toml', '[package]\nname = "agistack-plugin-sdk"\nversion = "0.2.0"\n[dependencies]\nagistack-plugin-abi = { path = "../plugin-abi" }\n');
  write('crates/plugin-sdk/src/lib.rs', 'pub fn sdk_call() -> u32 { agistack_plugin_abi::ABI_VER }\n');
  write('crates/core/Cargo.toml', '[package]\nname = "agistack-core"\nversion = "0.2.0"\n');
  write('crates/core/src/lib.rs', 'pub fn core_id() -> u32 { 7 }\n');
  write('crates/lsp/Cargo.toml', '[package]\nname = "agistack-lsp"\nversion = "0.2.0"\n[dependencies]\nagistack-core = { path = "../core" }\n');
  write('crates/lsp/src/client.rs', 'pub fn connect() -> u32 { 1 }\n#[cfg(unix)]\npub fn unix_fd() -> u32 { 10 }\n');
  write('apps/lsp-mcp/Cargo.toml', '[package]\nname = "agistack-lsp-mcp"\nversion = "0.2.0"\n[dependencies]\nagistack-lsp = { path = "../../crates/lsp" }\n');
  write('apps/lsp-mcp/src/main.rs', 'fn main() {}\n');
  write('apps/operator/Cargo.toml', '[package]\nname = "agistack-operator"\nversion = "0.2.0"\n[dependencies]\nkube = "1"\n');
  write('apps/operator/src/main.rs', 'fn main() {}\n');

  write('plugins/agistack.agent-runtime/agistack-plugin.toml', [
    'schema_version = "2.1"',
    'id = "agistack.agent-runtime"',
    'name = "Agent Runtime"',
    `version = "${agentVersion}"`,
    '[compatibility]',
    'host_api = "^0.2.0"',
    '[runtime]',
    'kind = "wasm_module"',
    'parallel = true',
    'entry = "backend/plugin.wasm"',
    '[assets]',
    'ui_dir = "ui"',
  ].join('\n'));
  write('plugins/agistack.agent-runtime/backend/Cargo.toml', [
    '[package]',
    'name = "agistack-agent-runtime"',
    `version = "${agentVersion}"`,
    '[dependencies]',
    'agistack-plugin-sdk = { path = "../../../crates/plugin-sdk" }',
  ].join('\n'));
  write('plugins/agistack.agent-runtime/backend/src/lib.rs', 'pub fn run_agent() -> u32 { 1 }\n');
  write('plugins/agistack.agent-runtime/ui/package.json', JSON.stringify({
    name: '@agistack/agent-runtime-ui', version: agentVersion, dependencies: {},
  }, null, 2));
  write('plugins/agistack.agent-runtime/ui/src/index.tsx', 'export const App = () => "v1";\n');

  const botDepBlock = botDepRange
    ? `\n[[dependencies]]\ntarget = "agistack.agent-runtime"\noptional = false\nversion_range = "${botDepRange}"\n`
    : '';
  write('plugins/agistack.bot/agistack-plugin.toml', [
    'schema_version = "2.1"',
    'id = "agistack.bot"',
    'name = "Bot"',
    `version = "${botVersion}"`,
    '[compatibility]',
    'host_api = "^0.2.0"',
    '[runtime]',
    'kind = "wasm_module"',
    'parallel = true',
    'entry = "backend/plugin.wasm"',
  ].join('\n') + botDepBlock);
  write('plugins/agistack.bot/backend/Cargo.toml', [
    '[package]',
    'name = "agistack-bot"',
    `version = "${botVersion}"`,
    '[dependencies]',
    'agistack-plugin-sdk = { path = "../../../crates/plugin-sdk" }',
  ].join('\n'));
  write('plugins/agistack.bot/backend/src/lib.rs', 'pub fn run_bot() -> u32 { 1 }\n');

  write('plugins/agistack.lsp/agistack-plugin.toml', [
    'schema_version = "2.1"',
    'id = "agistack.lsp"',
    'name = "LSP"',
    `version = "${lspVersion}"`,
    '[compatibility]',
    'host_api = "^0.2.0"',
    '[runtime]',
    'kind = "mcp"',
    'parallel = true',
    '[[runtime.mcp_servers]]',
    'name = "agistack_lsp"',
    'transport = "stdio"',
    'program = "agistack-lsp-mcp"',
    'sidecar_bin = "agistack-lsp-mcp"',
  ].join('\n'));
  write('plugins/agistack.lsp/backend/Cargo.toml', [
    '[package]',
    'name = "agistack-lsp-plugin"',
    `version = "${lspVersion}"`,
  ].join('\n'));
  write('packages/plugin-bundler/src/index.mjs', 'export function pluginPreset() { return {}; }\n');

  if (includeCurated) {
    write('crates/plugins/src/builtin_catalog.rs', [
      'fn demo() -> CuratedPluginEntry {',
      '    CuratedPluginEntry {',
      '        id: "agistack-plugin-json-tools".into(),',
      '        name: "JSON Tools".into(),',
      '        version: "2.0.0".into(),',
      '        kind: PluginRuntimeKind::WasmJs,',
      '        engine_range: "^0.2.0".into(),',
      '    }',
      '}',
    ].join('\n'));
    write('crates/plugins/examples/export_curated.rs', 'if entry.version == "2.0.0" { let v = "2.0.1"; }\n');
  }

  write('Cargo.lock', [
    'version = 4',
    '[[package]]',
    'name = "agistack-agent-runtime"',
    `version = "${agentVersion}"`,
    'dependencies = ["agistack-plugin-sdk"]',
    '[[package]]',
    'name = "agistack-bot"',
    `version = "${botVersion}"`,
    'dependencies = ["agistack-plugin-sdk"]',
    '[[package]]',
    'name = "agistack-plugin-sdk"',
    'version = "0.2.0"',
    'dependencies = ["agistack-plugin-abi"]',
    '[[package]]',
    'name = "agistack-plugin-abi"',
    'version = "0.2.0"',
    'dependencies = ["serde"]',
    '[[package]]',
    'name = "agistack-lsp-mcp"',
    'version = "0.2.0"',
    'dependencies = ["agistack-lsp"]',
    '[[package]]',
    'name = "agistack-lsp"',
    'version = "0.2.0"',
    'dependencies = ["agistack-core"]',
    '[[package]]',
    'name = "agistack-core"',
    'version = "0.2.0"',
    '[[package]]',
    'name = "agistack-operator"',
    'version = "0.2.0"',
    'dependencies = ["kube"]',
    '[[package]]',
    'name = "serde"',
    'version = "1.0.219"',
    `checksum = "${'a'.repeat(64)}"`,
    '[[package]]',
    'name = "kube"',
    'version = "0.99.0"',
    `checksum = "${'b'.repeat(64)}"`,
  ].join('\n'));

  function buildBaseline(overrides = {}) {
    const inv = loadWorkspaceInventory(root);
    const graph = resolvePluginGraph(root, inv);
    const packages = {};
    for (const plugin of inv.allPlugins) {
      const node = graph.nodes.get(plugin.id);
      const variantDigests = {};
      for (const target of node.targetVariants) {
        variantDigests[target] = sha256(`${plugin.id}:${target}:${node.contentDigest}`);
      }
      const exported = plugin.exportedVersions?.length ? plugin.exportedVersions : [plugin.version];
      const latestStable = maxSemver(exported.filter((v) => !isPrerelease(v)));
      const latestPre = maxSemver(exported.filter((v) => isPrerelease(v)));
      packages[plugin.id] = {
        kind: plugin.origin,
        latest_stable_version: latestStable,
        latest_prerelease_version: latestPre,
        exported_versions: exported,
        schema_version: plugin.schemaVersion,
        input_digest: node.inputDigest,
        content_digest: node.contentDigest,
        checksums_sha256: sha256(JSON.stringify(variantDigests)),
        variant_digests: variantDigests,
        signer_key_id: TRUSTED_KEY_ID,
        trusted: true,
        corrupted: false,
        ...(plugin.contractFingerprint ? { contract_fingerprint: plugin.contractFingerprint } : {}),
        ...(plugin.serviceContracts && Object.keys(plugin.serviceContracts).length > 0
          ? { service_contracts: { ...plugin.serviceContracts } }
          : {}),
        ...(plugin.hostApiRange ? { host_api: plugin.hostApiRange } : {}),
        ...(Array.isArray(plugin.requiredCapabilities) && plugin.requiredCapabilities.length > 0
          ? { required_capabilities: [...plugin.requiredCapabilities] }
          : {}),
        ...(overrides[plugin.id] ?? {}),
      };
    }
    return {
      schema_version: 1,
      trusted_publisher_key_id: TRUSTED_KEY_ID,
      packages,
    };
  }

  function writeChangeset(filename, doc) {
    write(`.changesets/${filename}`, `${JSON.stringify(doc, null, 2)}\n`);
  }

  return { root, write, buildBaseline, writeChangeset, MULTI_PLATFORM_TARGETS };
}

// Offline subprocess double for the Rust payload-digest command. The caller
// chooses the archive receipts, including missing and malformed payload cases.
export function archiveFixtureArgs(fx, state, { unchanged = [], missing = [] } = {}) {
  const published = 'target/published';
  const candidates = 'target/candidates';
  const cli = 'target/mock-plugin';
  fx.write(cli, `#!/usr/bin/env node
const fs = require('node:fs');
const [command, subcommand, archive, flag, keys] = process.argv.slice(2);
if (command !== 'plugin' || subcommand !== 'payload-digest') process.exit(1);
if (archive.includes('published') && (flag !== '--trusted-keys' || !fs.existsSync(keys))) process.exit(1);
process.stdout.write(fs.readFileSync(archive));
`);
  chmodSync(path.join(fx.root, cli), 0o755);
  const inventory = loadWorkspaceInventory(fx.root);
  for (const [id, entry] of Object.entries(state.packages)) {
    const version = entry.release_tag?.split('@').at(-1) ?? entry.latest_stable_version;
    const name = `${id}-${version}.agipkg`;
    const program_variants = Object.fromEntries(
      inventory.byId.get(id).mcpPrograms.map((program) => [
        program, restrictedMcp(inventory.byId.get(id).manifest) ? LINUX_TARGETS : MULTI_PLATFORM_TARGETS,
      ]),
    );
    const plugin = inventory.byId.get(id);
    const prior = {
      dependency_metadata: { dependencies: plugin.dependencies, provides: plugin.manifest?.provides ?? [],
        events: plugin.manifest?.events, delivery: plugin.manifest?.delivery },
      plugin_id: id, version, checksums_sha256: 'a'.repeat(64),
      archive_sha256: entry.archive_sha256, signer_key_id: entry.signer_key_id,
      trusted: true, program_variants,
    };
    fx.write(`${published}/${name}`, JSON.stringify(prior));
    if (missing.includes(id)) continue;
    fx.write(`${candidates}/${name}`, JSON.stringify({
      ...prior,
      trusted: false,
      signer_key_id: null,
      archive_sha256: 'b'.repeat(64),
      checksums_sha256: (unchanged.includes(id) ? 'a' : 'b').repeat(64),
    }));
  }
  return ['--published-dir', published, '--candidate-dir', candidates, '--plugin-cli', cli];
}

export const DESKTOP_020_POLICY = {
  schema_version: 1,
  host_releases: [
    {
      id: 'desktop-0.2.0',
      host_version: '0.2.0',
      client_version: '0.2.0',
      host_api: '0.2.0',
      max_schema_version: '2.2',
      channel: 'stable',
      capabilities: ['execution:process'],
      service_contracts: { bot: ['2.0.0'] },
    },
  ],
  legacy_v1_caps: { 'agistack.bot': '0.3.7' },
  legacy_v1_allowed_versions: { 'agistack.bot': ['0.3.7', '0.3.6'] },
  legacy_v1_upgrade_notes: {},
  package_overrides: {
    'agistack.bot@0.3.6': {
      expected_sha256: 'be20cdb893be31779befeb4d0e853ea1cee8e7395c8e7218e013be6df5c5efd5',
      service_contracts: { bot: '^2.0.0' },
      verified_baselines: ['desktop-0.2.0'],
    },
    'agistack.bot@0.3.7': {
      expected_sha256: '2a4eabf7e134401f3ff80898c4f19be7d660079aef7596554a48268c31c0676d',
      service_contracts: { bot: '^2.0.0' },
      verified_baselines: ['desktop-0.2.0'],
    },
    'agistack.bot@0.4.0': {
      service_contracts: { bot: '^2.1.0' },
      min_host_version: '0.3.0',
      min_client_version: '0.3.0',
    },
  },
};
