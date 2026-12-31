import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';

import { cargoMetadata, checkPluginWorkspace } from './plugin-workspace.mjs';

function workspace(t, members) {
  const root = mkdtempSync(path.join(os.tmpdir(), 'agistack-workspace-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  writeFileSync(path.join(root, 'Cargo.toml'),
    `[workspace]\nresolver = "2"\nmembers = ${JSON.stringify(Object.keys(members))}\n`);
  for (const [dir, dependencies] of Object.entries(members)) {
    const crate = path.join(root, dir);
    mkdirSync(path.join(crate, 'src'), { recursive: true });
    writeFileSync(path.join(crate, 'src/lib.rs'), '');
    const name = dir.split('/').join('-');
    writeFileSync(path.join(crate, 'Cargo.toml'),
      `[package]\nname = "${name}"\nversion = "0.1.0"\nedition = "2021"\n${dependencies}\n`);
  }
  return root;
}

test('accepts public sibling contracts and ignores a JS-only backend', (t) => {
  const root = workspace(t, {
    'plugins/report/backend': '[dependencies]\ntypes = { package = "plugins-plan-contracts", path = "../../plan/contracts" }',
    'plugins/plan/contracts': '',
  });
  mkdirSync(path.join(root, 'plugins/plan/backend'));
  writeFileSync(path.join(root, 'plugins/plan/backend/package.json'), '{}');
  assert.doesNotThrow(() => checkPluginWorkspace(cargoMetadata(root)));
});

test('rejects a Rust plugin omitted from the workspace', (t) => {
  const root = workspace(t, { 'crates/core': '' });
  mkdirSync(path.join(root, 'plugins/demo/backend'), { recursive: true });
  writeFileSync(path.join(root, 'plugins/demo/backend/Cargo.toml'), '[package]');
  assert.throws(() => checkPluginWorkspace(cargoMetadata(root)), /plugins.demo.backend.*workspace/);
});

test('rejects a renamed optional dependency on the private host', (t) => {
  const root = workspace(t, {
    'apps/host': '',
    'plugins/plan/backend': '[dependencies]\nextra = { package = "apps-host", path = "../../../apps/host", optional = true }',
  });
  assert.throws(() => checkPluginWorkspace(cargoMetadata(root)), /plugins.plan.backend.*apps.host/);
});

test('rejects an indirect dependency on a sibling backend through a build dependency', (t) => {
  const root = workspace(t, {
    'plugins/plan/backend': '[build-dependencies]\ncrates-helper = { path = "../../../crates/helper" }',
    'crates/helper': '[dependencies]\nplugins-report-backend = { path = "../../plugins/report/backend" }',
    'plugins/report/backend': '',
  });
  assert.throws(() => checkPluginWorkspace(cargoMetadata(root)), /crates.helper.*plugins.report.backend/);
});

test('contracts cannot depend on their own implementation or the plugin manager', (t) => {
  const root = workspace(t, {
    'plugins/plan/backend': '',
    'crates/plugins': '',
    'plugins/plan/contracts': `[dependencies]
plugins-plan-backend = { path = "../backend" }
crates-plugins = { path = "../../../crates/plugins" }`,
  });
  assert.throws(() => checkPluginWorkspace(cargoMetadata(root)), (err) =>
    err.message.includes('plugins/plan/backend') && err.message.includes('crates/plugins'));
});

test('products retain independent Wasm guests and cannot import a sibling implementation', t => {
  const root = workspace(t, {
    'plugins/agistack.main/backend': '[lib]\ncrate-type = ["cdylib"]',
    'plugins/agistack.extra/backend': '[lib]\ncrate-type = ["cdylib"]',
  });
  const runtime = path.join(root, 'crates/runtime/src');
  mkdirSync(runtime, { recursive: true });
  writeFileSync(path.join(runtime, 'families.rs'),
    'pub const PLUGIN_FAMILIES: &[&[&str]] = &[&["agistack.main", "agistack.extra"]];');
  for (const id of ['agistack.main', 'agistack.extra']) {
    writeFileSync(path.join(root, 'plugins', id, 'agistack-plugin.toml'),
      `id = "${id}"\nversion = "0.1.0"\n[runtime]\nkind = "wasm_module"\nentry = "backend/plugin.wasm"\n`);
  }
  const backend = id => path.join(root, 'plugins', 'agistack.' + id, 'backend');
  const packages = ['main', 'extra'].map(id => ({
    manifest_path: path.join(backend(id), 'Cargo.toml'),
    targets: [{ crate_types: ['cdylib'] }], dependencies: [],
  }));
  const metadata = { workspace_root: root, packages };
  assert.doesNotThrow(() => checkPluginWorkspace(metadata));
  packages[1].targets[0].crate_types = ['rlib'];
  assert.throws(() => checkPluginWorkspace(metadata), /agistack.extra.*cdylib/);
  packages[1].targets[0].crate_types = ['cdylib'];
  packages[0].dependencies.push({ path: backend('extra') });
  assert.throws(() => checkPluginWorkspace(metadata), /agistack.main.backend.*agistack.extra.backend/);
});
