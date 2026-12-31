import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';
import test from 'node:test';

import { checkStaticElf } from './build-restricted-mcp.mjs';
import { inventoryForBuild, planPluginBuild } from './ci-plugin-plan.mjs';
import { affectedPluginsForFiles, resolvePluginGraph } from './plugin-governance/dependency-graph.mjs';
import { createSyntheticWorkspace } from './plugin-governance/fixtures.mjs';
import { restrictedMcpError } from './plugin-governance/restricted-mcp.mjs';
import { parseToml } from './plugin-governance/toml.mjs';

const source = readFileSync('scripts/examples/restricted-mcp/agistack-plugin.toml', 'utf8');

test('restricted MCP cannot inherit a local command, environment or working directory', () => {
  const manifest = parseToml(source);
  assert.equal(restrictedMcpError(manifest), null);
  for (const key of ['cwd', 'env', 'command', 'args', 'sidecar_setting', 'workspace_snapshot']) {
    const bad = structuredClone(manifest);
    bad.runtime.mcp_servers[0][key] = 'unsafe';
    assert.match(restrictedMcpError(bad), /stdio/);
  }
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
