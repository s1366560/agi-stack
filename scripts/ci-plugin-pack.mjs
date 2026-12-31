#!/usr/bin/env node
// Build unsigned previews in one checkout, with a separate result for each plugin.
import { execFileSync } from 'node:child_process';
import { appendFileSync, existsSync, lstatSync, mkdirSync, readdirSync } from 'node:fs';
import { join } from 'node:path';

import { inventoryForBuild, MAX_BATCH_SIZE } from './ci-plugin-plan.mjs';
import { buildRestrictedMcp } from './build-restricted-mcp.mjs';
import { restrictedMcp } from './plugin-governance/restricted-mcp.mjs';
import { PROGRAM_SPECS } from './plugin-programs.mjs';

// Only the batch runner should write step outputs and the summary.
const { GITHUB_OUTPUT, GITHUB_STEP_SUMMARY, ...buildEnv } = process.env;
const { PLUGIN_IDS, NATIVE, RUNNER_TEMP } = buildEnv;

function batch() {
  const ids = JSON.parse(PLUGIN_IDS);
  if (!Array.isArray(ids) || !ids.length || ids.length > MAX_BATCH_SIZE || new Set(ids).size !== ids.length) {
    throw new Error(`Expected 1 to ${MAX_BATCH_SIZE} unique official plugin IDs`);
  }
  if (NATIVE !== 'true' && NATIVE !== 'false') throw new Error('Expected NATIVE=true or false');
  const { officialPlugins } = inventoryForBuild(process.cwd());
  return ids.map(id => {
    const plugin = officialPlugins.find(p => p.id === id);
    if (!plugin) throw new Error('Unknown official plugin');
    const specs = PROGRAM_SPECS.filter(spec => 'agistack.' + spec.plugin === id);
    const programs = new Set(restrictedMcp(plugin.manifest) ? [] : plugin.mcpPrograms.map(name => 'mcp/' + name));
    if (plugin.uiCompanionProgram) programs.add('companion/' + plugin.uiCompanionProgram);
    if (plugin.desktopHelperProgram) programs.add('helper/' + plugin.desktopHelperProgram);
    if ((specs.length > 0) !== (NATIVE === 'true') || specs.length !== programs.size
        || specs.some(spec => !programs.has(spec.kind + '/' + spec.program))) {
      throw new Error('Native build plan mismatch for ' + id);
    }
    return plugin;
  });
}

function tools(plugins) {
  if (plugins.some(p => restrictedMcp(p.manifest))) appendFileSync(GITHUB_OUTPUT, 'restricted=true\n');
  const wasm = plugins.some(p => p.kind === 'wasm_module');
  const js = plugins.some(p => p.hasUi || p.kind === 'wasm_js');
  appendFileSync(GITHUB_OUTPUT, `wasm=${wasm}\njs=${js}\n`);
}

function packOne({ id, dir, version, manifest }, out) {
  if (restrictedMcp(manifest)) buildRestrictedMcp(dir, { install: true, env: buildEnv });
  const options = { stdio: 'inherit', env: buildEnv };
  if (NATIVE === 'true') {
    execFileSync(process.execPath, [
      join(import.meta.dirname, 'plugin-programs.mjs'), join(RUNNER_TEMP, 'mcp-artifacts'),
      '--plugins', JSON.stringify([id]),
    ], options);
  }
  mkdirSync(out);
  // Source pack runs the Host's strict project checks and validates archive identity.
  const cli = existsSync('./target/debug/agistack-plugin') ? './target/debug/agistack-plugin' : './target/debug/agistack-host';
  execFileSync(cli, ['plugin', 'pack', dir, '--locked', '--out-dir', out], options);
  const files = readdirSync(out);
  if (files.length !== 1 || files[0] !== `${id}-${version}.agipkg`) {
    throw new Error('Expected exactly one archive matching the plugin ID and version');
  }
  const archive = lstatSync(join(out, files[0]));
  if (!archive.isFile() || !archive.size) throw new Error('Expected a nonempty regular archive');
}

function pack(plugins) {
  const root = join(RUNNER_TEMP, 'unsigned');
  mkdirSync(root);
  const summary = ['### Unsigned plugin packages', '', '| Plugin | Result |', '| --- | --- |'];
  for (const [index, plugin] of plugins.entries()) {
    const { id } = plugin;
    console.log('::group::Pack ' + id);
    try {
      packOne(plugin, join(root, id));
      // Preserve matrix indices even when an earlier package failed.
      appendFileSync(GITHUB_OUTPUT, `package_${index}=${id}\n`);
      summary.push(`| ${id} | Success |`);
    } catch (error) {
      const message = error.message.replaceAll('%', '%25').replaceAll('\r', '%0D').replaceAll('\n', '%0A');
      console.error(`::error title=Failed to pack ${id}::${message}`);
      summary.push(`| ${id} | Failed |`);
      process.exitCode = 1;
    } finally {
      console.log('::endgroup::');
    }
  }
  appendFileSync(GITHUB_STEP_SUMMARY, summary.join('\n') + '\n');
}

const [mode, ...extra] = process.argv.slice(2);
if (extra.length || !['--tools', '--pack'].includes(mode)) throw new Error('Expected --tools or --pack');
if (mode === '--tools') tools(batch());
else pack(batch());
