#!/usr/bin/env node
// Plan unsigned builds from the same packaged inputs as release governance.
// This script never allocates versions, signs packages or publishes artifacts.
import { appendFileSync, existsSync, lstatSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { isDeepStrictEqual, parseArgs } from 'node:util';

import { planCiImpact, resolveChangedFiles } from './ci-impact.mjs';
import { PROGRAM_SPECS } from './plugin-programs.mjs';
import { AUTOMATIONS, COMPONENTS } from './plugin-governance/automation-bundle.mjs';
import { loadBaseline } from './plugin-governance/baseline.mjs';
import { affectedPluginsForFiles, resolvePluginGraph } from './plugin-governance/dependency-graph.mjs';
import { loadWorkspaceInventory } from './plugin-governance/inventory.mjs';
import { readGitBlobAtCommit, resolveGitCommitOid } from './plugin-governance/l1-ref-diff.mjs';
import { verifyReleasePlan } from './plugin-governance/plan-validator.mjs';
import { restrictedMcp, restrictedMcpError } from './plugin-governance/restricted-mcp.mjs';
import { parseToml } from './plugin-governance/toml.mjs';

const nativeIds = new Set(PROGRAM_SPECS.map(({ plugin }) => 'agistack.' + plugin));
// Each slot has an independent artifact upload in plugin-pack.yml.
export const MAX_BATCH_SIZE = 6;
const globalInputs = new Set([
  'rust-toolchain.toml', '.node-version', 'pnpm-workspace.yaml', 'package.json', '.npmrc',
  '.github/workflows/plugin-build.yml', 'scripts/ci-plugin-plan.mjs', 'scripts/ci-impact.mjs',
  '.github/workflows/plugin-pack.yml', '.github/workflows/plugin-cli.yml', 'scripts/ci-plugin-pack.mjs',
  'apps/host/src/plugin_cli.rs', 'schemas/agistack-plugin.schema.json',
]);
const nativeInputs = new Set([
  '.github/workflows/plugin-market-index.yml', '.github/workflows/plugin-programs.yml',
  'scripts/plugin-programs.mjs', 'scripts/plugin-programs.test.mjs', 'scripts/lib/plugin-programs.test.mjs',
  'crates/plugins/src/program.rs',
]);

export function inventoryForBuild(repoRoot) {
  if (!lstatSync(path.join(repoRoot, 'plugins')).isDirectory()) throw new Error('Invalid plugins directory');
  const inventory = loadWorkspaceInventory(repoRoot);
  for (const plugin of inventory.officialPlugins) {
    // IDs also become path components, artifact names and single-line workflow outputs.
    if (!/^agistack\.[a-z0-9][a-z0-9._-]*$/.test(plugin.id) || plugin.id.length > 128 || plugin.id.includes('..')
        || !lstatSync(path.join(repoRoot, plugin.dir, 'agistack-plugin.toml')).isFile()) {
      throw new Error('Unsafe official plugin ID or manifest');
    }
    if (restrictedMcp(plugin.manifest)) {
      const error = restrictedMcpError(plugin.manifest);
      if (error) throw new Error(error);
      if (nativeIds.has(plugin.id) || plugin.uiCompanionProgram || plugin.desktopHelperProgram) {
        throw new Error('Restricted MCP cannot share a desktop program matrix for ' + plugin.id);
      }
      continue;
    }
    const programs = [...plugin.mcpPrograms, plugin.uiCompanionProgram, plugin.desktopHelperProgram].filter(Boolean);
    for (const program of programs) {
      if (!PROGRAM_SPECS.some(spec => 'agistack.' + spec.plugin === plugin.id && spec.program === program)) {
        throw new Error('Missing native PROGRAM_SPECS entry for ' + plugin.id);
      }
    }
  }
  return inventory;
}

// Balance the last two batches as well (seven plugins run as 4 + 3, not 6 + 1).
function batches(ids) {
  const count = Math.ceil(ids.length / MAX_BATCH_SIZE);
  return Array.from({ length: count }, (_, i) => ({
    batch: i + 1,
    plugins: ids.slice(Math.ceil(i * ids.length / count), Math.ceil((i + 1) * ids.length / count)),
  }));
}

function selection(ids, reasons) {
  // Unsigned CI builds the inputs. The signed catalog suite and official
  // publisher assemble and verify the envelope after signing both components.
  const selected = new Set(ids);
  if (selected.delete(AUTOMATIONS)) {
    for (const id of COMPONENTS) selected.add(id);
    reasons = [...reasons, 'Automations is assembled from both signed components'];
  }
  const plugin_ids = [...selected].sort();
  const native_ids = plugin_ids.filter(id => nativeIds.has(id));
  const portable_ids = plugin_ids.filter(id => !nativeIds.has(id));
  return {
    plugin_ids, native_ids, portable_ids,
    portable_batches: batches(portable_ids), native_batches: batches(native_ids),
    run_plugins: plugin_ids.length > 0,
    run_native: native_ids.length > 0, reasons,
  };
}

function manual(plugins, all) {
  if (plugins === 'all') return selection(all, ['All official plugins requested']);
  const ids = plugins.split(',').map(id => id.trim());
  if (/[\r\n]/.test(plugins) || ids.some(id => !all.has(id))) {
    throw new Error('Expected all or a comma-separated list of official plugin IDs (agistack.<name>)');
  }
  return selection(ids, ['Explicit plugin selection']);
}

function changedInputs(repoRoot, eventName, before) {
  if (eventName === 'pull_request') {
    return { ...resolveChangedFiles(repoRoot, { prMerge: true }), baseRef: 'HEAD^1' };
  }
  if (eventName === 'push' && /^[0-9a-f]{40}$/i.test(before) && !/^0+$/.test(before)) {
    return { ...resolveChangedFiles(repoRoot, { baseRef: before, direct: true }), baseRef: before };
  }
  return { ok: false };
}

// A new plugin normally adds workspace members. Only ignore that root manifest
// change when every previous member, setting, dependency and profile is intact.
function onlyRegistersPlugins(repoRoot, baseRef, statuses, all) {
  const oid = resolveGitCommitOid(repoRoot, baseRef);
  const source = readGitBlobAtCommit(repoRoot, oid, 'Cargo.toml');
  if (!source) return false;
  const base = parseToml(source);
  const head = parseToml(readFileSync(path.join(repoRoot, 'Cargo.toml'), 'utf8'));
  if (!Array.isArray(base.workspace?.members) || !Array.isArray(head.workspace?.members)) return false;
  const old = new Set(base.workspace.members);
  const added = head.workspace.members.filter(dir => !old.has(dir));
  if (!added.length || !added.every(dir => {
    const match = /^plugins\/([^/]+)\/(?:backend|contracts)$/.exec(dir);
    return match && all.has(match[1]) && statuses.get('plugins/' + match[1] + '/agistack-plugin.toml') === 'A'
      && statuses.get(dir + '/Cargo.toml') === 'A';
  })) return false;
  head.workspace.members = head.workspace.members.filter(dir => old.has(dir));
  return isDeepStrictEqual(base, head);
}

function globalInput(file) {
  if (globalInputs.has(file) || file.startsWith('.cargo/')) return true;
  if (/\.(?:test|spec)\.[cm]?[jt]sx?$|(?:^|\/)(?:tests|__tests__)\/|(?:^|\/|_)tests?\.rs$/.test(file)) return false;
  return file.startsWith('apps/plugin-cli/') || file.startsWith('apps/host/src/plugin_cli/')
    || file.startsWith('crates/plugins/src/agipkg/')
    || /^scripts\/plugin-governance\/(?:cargo-cfg|contract-audit|dependency-graph|inventory|l1-ref-diff|pnpm-lock|rust-.*|toml|ts-type-only)\.mjs$/.test(file);
}

export function planPluginBuild({
  repoRoot = process.cwd(), eventName = 'pull_request', before, labels = [], commitMessage = '',
  plugins, changedFiles,
} = {}) {
  const inventory = inventoryForBuild(repoRoot);
  const all = new Set(inventory.officialPlugins.map(p => p.id));
  if (plugins !== undefined) return manual(plugins, all);
  if (labels.includes('ci:full') || /\[ci\s+full\]/i.test(commitMessage)) {
    return selection(all, ['Full CI requested']);
  }

  const diff = changedFiles === undefined
    ? changedInputs(repoRoot, eventName, before)
    : { ok: true, files: changedFiles };
  if (!diff.ok || !diff.files.length) return selection(all, ['No reliable diff, building all official plugins']);
  for (const file of diff.files) {
    const owner = /^plugins\/(agistack\.[^/]+)/.exec(file)?.[1];
    if (owner && !all.has(owner)) return selection(all, ['Plugin removed, renamed or missing its manifest']);
    if (globalInput(file)) return selection(all, ['Shared plugin build or tooling change']);
  }

  try {
    let files = diff.files;
    // The package graph handles workspace paths and locks. Reuse CI's classification
    // for other inputs so a new build system cannot silently skip all packages.
    const other = files.filter(file => !/^(?:apps|crates|plugins|packages|\.changesets)\//.test(file)
      && !['Cargo.toml', 'Cargo.lock', 'pnpm-lock.yaml'].includes(file));
    if (other.length && planCiImpact({ repoRoot, changedFiles: other }).mode === 'full') {
      return selection(all, ['Unclassified or global CI inputs, building all official plugins']);
    }
    if (files.includes('Cargo.toml')) {
      if (!onlyRegistersPlugins(repoRoot, diff.baseRef, diff.statuses, all)) {
        return selection(all, ['Workspace build configuration changed']);
      }
      files = files.filter(file => file !== 'Cargo.toml');
    }
    const graph = resolvePluginGraph(repoRoot, inventory);
    const impacts = affectedPluginsForFiles(graph, files, { baseRef: diff.baseRef });
    if (files.some(file => nativeInputs.has(file))) {
      for (const id of nativeIds) {
        if (all.has(id) && !impacts.has(id)) impacts.set(id, ['native_build']);
      }
    }
    // A Release PR still needs preview builds. On main, the market workflow handles
    // its verified publish targets. Above GitHub's 300-file paths limit it may not run.
    const delegated = [];
    const planPath = 'market/release-plan.json';
    if (eventName === 'push' && diff.files.length <= 300 && files.includes(planPath)
        && existsSync(path.join(repoRoot, planPath))) {
      const liveBaseline = loadBaseline(path.join(repoRoot, 'market/release-state.json'), {
        trustedKeyIds: inventory.trustedPublisherKeyIds,
      });
      if (!verifyReleasePlan({ repoRoot, liveBaseline }).valid) {
        return selection(all, ['Invalid release plan, building all official plugins']);
      }
      const { items } = JSON.parse(readFileSync(path.join(repoRoot, planPath), 'utf8'));
      for (const item of items) {
        if (item.action === 'publish' && all.has(item.plugin_id) && impacts.delete(item.plugin_id)) {
          delegated.push(item.plugin_id);
        }
      }
    }
    const ids = [...impacts.keys()].filter(id => all.has(id));
    const reasons = ids.map(id => {
      const kinds = new Set(impacts.get(id).map(reason => reason.split(':')[0]));
      return id + ' (' + [...kinds].sort().join(', ') + ')';
    });
    if (delegated.length) reasons.push('Verified targets handled by Plugin Market Index: ' + delegated.join(', '));
    else if (!ids.length) reasons.push('No changed official package inputs');
    return selection(ids, reasons);
  } catch {
    return selection(all, ['Cannot resolve package dependencies, building all official plugins']);
  }
}

function run() {
  const { values } = parseArgs({
    options: {
      event: { type: 'string', default: process.env.GITHUB_EVENT_NAME ?? 'pull_request' },
      before: { type: 'string' }, labels: { type: 'string', default: '' },
      'commit-message': { type: 'string' }, plugins: { type: 'string' },
      'github-output': { type: 'string' }, 'step-summary': { type: 'string' },
    },
  });
  const plan = planPluginBuild({
    eventName: values.event, before: values.before, labels: values.labels.split(',').map(label => label.trim()),
    commitMessage: values['commit-message'], plugins: values.plugins,
  });
  const { reasons, ...outputs } = plan;
  if (values['github-output']) {
    const lines = Object.entries(outputs).map(([key, value]) => key + '=' + JSON.stringify(value));
    appendFileSync(values['github-output'], lines.join('\n') + '\n');
  }
  if (values['step-summary']) {
    appendFileSync(values['step-summary'], [
      '### Plugin build plan', '',
      '- Official plugins: ' + (plan.plugin_ids.join(', ') || 'none'),
      '- Native programs: ' + (plan.native_ids.join(', ') || 'none'),
      '- Packaging runners: ' + plan.portable_batches.length + ' portable, ' + plan.native_batches.length + ' native',
      '- Reasons: ' + reasons.join(', '), '', '',
    ].join('\n'));
  }
  process.stdout.write(JSON.stringify(plan, null, 2) + '\n');
}

if (process.argv[1] === fileURLToPath(import.meta.url)) run();
