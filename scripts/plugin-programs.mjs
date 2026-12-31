// Assemble native CI outputs before the standalone plugin CLI chunks, hashes and signs them.
import {copyFileSync, lstatSync, mkdirSync, readFileSync} from 'node:fs';
import {join} from 'node:path';
import {fileURLToPath} from 'node:url';
import {planCiImpact, resolveChangedFiles} from './ci-impact.mjs';

const supported = ['browser', 'lsp'];

function validateSelection(names) {
  if (!Array.isArray(names) || !names.length || names.some(name => !supported.includes(name))
      || new Set(names).size !== names.length) throw new Error('Invalid native program selection');
  return names;
}

export function programsForDispatch(dispatch) {
  if (dispatch.status !== 'READY' || !Array.isArray(dispatch.publish_targets)) throw new Error('Missing verified dispatch');
  const selected = dispatch.publish_targets.filter(t => t.is_mcp).map(t => {
    if (!t.plugin_id.startsWith('agistack.')) throw new Error('Invalid program id');
    return t.plugin_id.slice('agistack.'.length);
  }).sort();
  if (dispatch.needs_mcp_build !== Boolean(selected.length)) throw new Error('Inconsistent program dispatch');
  return selected.length ? validateSelection(selected) : [];
}

export function programsForPr(options) {
  const plan = planCiImpact(options);
  if (!plan.run_market_programs) return [];
  if (plan.mode !== 'incremental') return supported;
  const selected = new Set();
  const shared = [];
  for (const file of options.changedFiles) {
    if (/^(?:plugins\/agistack\.browser|apps\/browser-mcp|crates\/adapters-browser)\//.test(file)) selected.add('browser');
    else if (/^(?:plugins\/agistack\.lsp|apps\/lsp-mcp|crates\/lsp)\//.test(file)) selected.add('lsp');
    else shared.push(file);
  }
  // Unknown or shared build inputs retain full coverage, including forced full CI.
  if (!selected.size || (shared.length && planCiImpact({ ...options, changedFiles: shared }).run_market_programs)) return supported;
  return [...selected].sort();
}

const targets = ['linux', 'macos', 'windows'].flatMap(system =>
  ['x86_64', 'aarch64'].map(arch => system + '-' + arch));

export function checkSizes(sizes) {
  const mib = 1024 * 1024;
  if (sizes.some(n => !n || n > 48 * mib)) throw new Error('MCP program must be nonempty and at most 48 MiB');
  // The host also checks the final total including manifests and locales.
  if (sizes.reduce((sum, n) => sum + n, 0) >= 64 * mib) throw new Error('No room for metadata in 64 MiB package');
}

function matches(bytes, target) {
  if (bytes.length < 64) return false;
  const [os, arch] = target.split('-');
  const arm = arch === 'aarch64';
  if (os === 'linux') {
    return bytes.readUInt32BE(0) === 0x7f454c46 && bytes[4] === 2 && bytes[5] === 1
      && bytes.readUInt16LE(18) === (arm ? 183 : 62);
  }
  if (os === 'macos') {
    return bytes.readUInt32LE(0) === 0xfeedfacf && bytes.readUInt32LE(4) === (arm ? 0x100000c : 0x1000007);
  }
  const pe = bytes.readUInt32LE(60);
  return bytes.readUInt16LE(0) === 0x5a4d && pe + 6 <= bytes.length
    && bytes.readUInt32LE(pe) === 0x4550 && bytes.readUInt16LE(pe + 4) === (arm ? 0xaa64 : 0x8664);
}

export function assemblePrograms(downloads, plugins, selected = supported) {
  for (const plugin of validateSelection(selected)) {
    const variants = targets.map(target => {
      const name = 'agistack-' + plugin + '-mcp' + (target.startsWith('windows-') ? '.exe' : '');
      const file = join(downloads, 'mcp-' + target, name);
      const stat = lstatSync(file);
      if (!stat.isFile()) throw new Error('Expected regular program file ' + file);
      return {file, name, target, size:stat.size};
    });
    checkSizes(variants.map(v => v.size));
    const programs = join(plugins, 'agistack.' + plugin, 'programs');
    mkdirSync(programs);
    for (const {file, name, target} of variants) {
      if (!matches(readFileSync(file), target)) throw new Error('Wrong program format or architecture for ' + file);
      mkdirSync(join(programs, target));
      copyFileSync(file, join(programs, target, name));
    }
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [arg, value] = process.argv.slice(2);
  if (arg === '--for-dispatch') {
    console.log(programsForDispatch(JSON.parse(readFileSync(value, 'utf8'))).join(','));
  } else if (arg === '--for-pr') {
    const repoRoot = process.cwd();
    const { files, ok } = resolveChangedFiles(repoRoot, { prMerge: true });
    console.log(programsForPr({ repoRoot, changedFiles: files, diffOk: ok, eventName: process.env.GITHUB_EVENT_NAME,
      labels: (process.env.PR_LABELS ?? '').split(','), commitMessage: process.env.COMMIT_MSG ?? '' }).join(','));
  } else {
    assemblePrograms(arg, 'plugins', value?.split(','));
  }
}
