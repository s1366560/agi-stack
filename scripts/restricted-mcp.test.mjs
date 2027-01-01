import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import { join } from 'node:path';
import test from 'node:test';

import { buildRestrictedMcp, checkStaticElf } from './build-restricted-mcp.mjs';
import { inventoryForBuild, planPluginBuild } from './ci-plugin-plan.mjs';
import { affectedPluginsForFiles, MULTI_PLATFORM_TARGETS, resolvePluginGraph } from './plugin-governance/dependency-graph.mjs';
import { createSyntheticWorkspace } from './plugin-governance/fixtures.mjs';
import { restrictedMcp, restrictedMcpError } from './plugin-governance/restricted-mcp.mjs';
import { parseToml } from './plugin-governance/toml.mjs';

const source = readFileSync('scripts/examples/restricted-mcp/agistack-plugin.toml', 'utf8');

test('desktop v3 MCP profiles keep the native matrix and reject launch overrides before planning', t => {
  const fx = createSyntheticWorkspace(t, { includeCurated: false });
  for (const profile of ['browser', 'lsp']) {
    const id = 'agistack.' + profile;
    const file = `plugins/${id}/agistack-plugin.toml`;
    const source = readFileSync(file, 'utf8');
    fx.write(file, source);
    const manifest = parseToml(source);
    assert.equal(manifest.schema_version, '3.0');
    assert.equal(restrictedMcpError(manifest), null);
    assert.equal(restrictedMcp(manifest), false);
    const packed = structuredClone(manifest);
    packed.runtime.mcp_servers[0].program_variants = Object.fromEntries(MULTI_PLATFORM_TARGETS.map(id => [id, {}]));
    assert.equal(restrictedMcp(packed), false);
    assert.match(restrictedMcpError(packed), /desktop stdio/, 'sources cannot inject compiled variants');
    const graph = resolvePluginGraph(fx.root, inventoryForBuild(fx.root));
    assert.deepEqual(graph.nodes.get(id).targetVariants, MULTI_PLATFORM_TARGETS);
    const plan = planPluginBuild({ repoRoot: fx.root, plugins: id });
    assert.deepEqual(plan.native_ids, [id]);
    for (const edit of [
      m => { m.id = 'agistack.other'; },
      m => { m.compatibility.platforms = ['*']; },
      m => { m.compatibility.required_capabilities = []; },
      m => { m.compatibility.required_capabilities = 'host_port:desktop_stdio:v1'; },
      m => { m.settings.defaults.sidecar_bin = 'other'; },
      m => { m.runtime.mcp_servers[0].desktop_profile = 'other'; },
      m => { m.runtime.mcp_servers[0].workspace_snapshot = profile === 'browser'; },
      m => { m.runtime.mcp_servers[0].args = ['--other']; },
      m => { m.runtime.mcp_servers[0].required = true; },
      m => { m.runtime.mcp_servers.push(m.runtime.mcp_servers[0]); },
    ]) {
      const bad = structuredClone(manifest);
      edit(bad);
      assert.match(restrictedMcpError(bad), /desktop stdio/);
    }
    fx.write(file, source.replace('enabled = true', 'enabled = false'));
    assert.throws(() => inventoryForBuild(fx.root), /desktop stdio/);
    fx.write(file, source.replace('enabled = true', 'enabled = true\nprogram_variants = {}'));
    assert.throws(() => buildRestrictedMcp(join(fx.root, 'plugins', id)), /desktop stdio/);
    fx.write(file, source);
  }
});

test('restricted MCP cannot inherit a local command, environment or working directory', () => {
  const manifest = parseToml(source);
  assert.equal(restrictedMcpError(manifest), null);
  for (const key of ['cwd', 'env', 'command', 'args', 'sidecar_setting', 'workspace_snapshot']) {
    const bad = structuredClone(manifest);
    bad.runtime.mcp_servers[0][key] = 'unsafe';
    assert.match(restrictedMcpError(bad), /stdio/);
  }
  const longName = structuredClone(manifest);
  longName.runtime.mcp_servers[0].program = longName.runtime.mcp_servers[0].sidecar_bin = 'm'.repeat(97);
  assert.match(restrictedMcpError(longName), /stdio/);
  manifest.compatibility.required_capabilities = [];
  assert.match(restrictedMcpError(manifest), /host_port:restricted_stdio/);
});

test('static Linux MCP tracks program inputs independently of the desktop native matrix', (t) => {
  const fx = createSyntheticWorkspace(t);
  const id = 'agistack.echo';
  const file = 'plugins/' + id + '/program/src/main.rs';
  fx.write('plugins/' + id + '/agistack-plugin.toml', source.replace('example.echo', id));
  fx.write(file, 'fn main() {}');
  const inventory = inventoryForBuild(fx.root);
  const graph = resolvePluginGraph(fx.root, inventory);
  const node = graph.nodes.get(id);
  assert.deepEqual(node.targetVariants, ['linux-x86_64', 'linux-aarch64']);
  assert.deepEqual([...affectedPluginsForFiles(graph, [file]).keys()], [id]);
  const plan = planPluginBuild({ repoRoot: fx.root, plugins: id });
  assert.deepEqual(plan.plugin_ids, [id]);
  assert.equal(plan.run_native, false);
  fx.write(file, 'fn main() { println!("changed"); }');
  assert.notEqual(resolvePluginGraph(fx.root, inventory).nodes.get(id).contentDigest, node.contentDigest);
});

test('ELF validation rejects architecture mismatches, dynamic linking and incomplete tables', () => {
  const data = Buffer.alloc(64 + 56 * 2);
  data.set([127, 69, 76, 70, 2, 1]);
  data.writeUInt16LE(2, 16);
  data.writeUInt16LE(62, 18);
  data.writeBigUInt64LE(64n, 32);
  data.writeUInt16LE(56, 54);
  data.writeUInt16LE(2, 56);
  data.writeUInt32LE(1, 64);
  data.writeUInt32LE(5, 68);
  assert.doesNotThrow(() => checkStaticElf(data, 'linux-x86_64'));
  assert.throws(() => checkStaticElf(data, 'linux-aarch64'), /static ELF/);
  assert.throws(() => checkStaticElf(data.subarray(0, -1), 'linux-x86_64'), /static ELF/);
  for (const type of [2, 3]) {
    data.writeUInt32LE(type, 64 + 56);
    assert.throws(() => checkStaticElf(data, 'linux-x86_64'), /static ELF/);
  }
});
