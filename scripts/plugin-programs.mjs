// Assemble native CI outputs before the standalone plugin CLI chunks, hashes and signs them.
import { copyFileSync, lstatSync, mkdirSync, readFileSync, realpathSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

export const MIB = 1024 * 1024;
export const MCP_MAX_BYTES = 48 * MIB;
export const COMPANION_MAX_BYTES = 9 * MIB;
export const COMPANION_SUM_MAX_BYTES = 54 * MIB;
export const ARCHIVE_MAX_BYTES = 64 * MIB;

export const PROGRAM_SPECS = Object.freeze([
  Object.freeze({ plugin: 'browser', program: 'agistack-browser-mcp', kind: 'mcp' }),
  Object.freeze({ plugin: 'cua', program: 'agistack-cua-helper', kind: 'helper' }),
  Object.freeze({ plugin: 'lsp', program: 'agistack-lsp-mcp', kind: 'mcp' }),
  Object.freeze({ plugin: 'opensky', program: 'agistack-opensky-ui', kind: 'companion' }),
]);

const targets = ['linux', 'macos', 'windows'].flatMap((system) =>
  ['x86_64', 'aarch64'].map((arch) => `${system}-${arch}`),
);

const pluginId = ({ plugin }) => `agistack.${plugin}`;
const nativeIds = new Set(PROGRAM_SPECS.map(pluginId));

function programsFor(ids) {
  if (!Array.isArray(ids) || ids.some(id => !nativeIds.has(id)) || new Set(ids).size !== ids.length) {
    throw new Error('Expected an array of unique native plugin IDs');
  }
  // Derive package names and build order only from the checked-in specs.
  return PROGRAM_SPECS.filter(spec => ids.includes(pluginId(spec)));
}

function programsForDispatch(dispatch) {
  const targets = dispatch?.publish_targets;
  if (dispatch?.status !== 'READY' || !Array.isArray(dispatch.blockers) || dispatch.blockers.length
      || !Array.isArray(targets) || targets.some(t => !t?.plugin_id || typeof t.plugin_id !== 'string'
        || t.is_mcp !== nativeIds.has(t.plugin_id))) {
    throw new Error('Invalid native publish targets');
  }
  const programs = programsFor(targets.filter(t => t.is_mcp).map(t => t.plugin_id));
  if (dispatch.needs_mcp_build !== (programs.length > 0)) {
    throw new Error('Inconsistent native build flag');
  }
  return programs;
}

function selectPrograms(option, value) {
  if (!option) return PROGRAM_SPECS;
  if (option === '--plugin-dir') {
    const requested = realpathSync(value);
    return PROGRAM_SPECS.filter(spec => requested === realpathSync(join('plugins', pluginId(spec))));
  }
  // The workflow supplies a dispatch file only after signed verification succeeds.
  // Any unrecognized ID or incomplete selection must build the entire known set.
  try {
    if (option === '--dispatch') return programsForDispatch(JSON.parse(readFileSync(value, 'utf8')));
    if (option === '--plugins') return programsFor(JSON.parse(value));
  } catch {
    console.warn('Invalid native program selection. Building all native programs.');
    return PROGRAM_SPECS;
  }
  throw new Error('Unknown native program selector');
}

export function checkSizes(sizes) {
  if (!Array.isArray(sizes) || sizes.length === 0) {
    throw new Error('MCP program must have at least one target');
  }
  if (sizes.some((n) => !Number.isFinite(n) || n <= 0 || n > MCP_MAX_BYTES)) {
    throw new Error('MCP program must be nonempty and at most 48 MiB');
  }
  // The host also checks the final total including manifests and locales.
  if (sizes.reduce((sum, n) => sum + n, 0) >= ARCHIVE_MAX_BYTES) {
    throw new Error('No room for metadata in 64 MiB package');
  }
}

export function checkCompanionSizes(sizes) {
  if (!Array.isArray(sizes) || sizes.length === 0) {
    throw new Error('Native companion program must have at least one target');
  }
  if (sizes.some((n) => !Number.isFinite(n) || n <= 0 || n > COMPANION_MAX_BYTES)) {
    throw new Error('Native companion program must be nonempty and at most 9 MiB');
  }
  const total = sizes.reduce((sum, n) => sum + n, 0);
  if (total >= ARCHIVE_MAX_BYTES) {
    throw new Error('No room for metadata in 64 MiB package');
  }
  if (total > COMPANION_SUM_MAX_BYTES) {
    throw new Error('Combined native companion binaries exceed 54 MiB budget (64 MiB archive limit)');
  }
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

export function assemblePrograms(downloads, plugins, specs = PROGRAM_SPECS) {
  const prepared = specs.map(({ plugin, program, kind }) => {
    const variants = targets.map((target) => {
      const name = program + (target.startsWith('windows-') ? '.exe' : '');
      const file = join(downloads, `mcp-${target}`, name);
      const stat = lstatSync(file);
      if (!stat.isFile()) throw new Error(`Expected regular program file ${file}`);
      return { file, name, target, size: stat.size };
    });
    const sizes = variants.map((v) => v.size);
    if (kind === 'companion' || kind === 'helper') checkCompanionSizes(sizes);
    else checkSizes(sizes);
    for (const { file, target } of variants) {
      if (!matches(readFileSync(file), target)) {
        throw new Error(`Wrong program format or architecture for ${file}`);
      }
    }
    return { plugin, variants };
  });

  for (const { plugin, variants } of prepared) {
    const programs = join(plugins, `agistack.${plugin}`, 'programs');
    mkdirSync(programs);
    for (const { file, name, target } of variants) {
      mkdirSync(join(programs, target));
      copyFileSync(file, join(programs, target, name));
    }
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const [command, option, value, ...extra] = process.argv.slice(2);
  if (!command || extra.length || (option !== undefined && !value)) {
    throw new Error('Expected <downloads> [--plugins <json>] or --select [--plugins <json> | --dispatch <file> | --plugin-dir <dir>]');
  }
  if (command === '--select') {
    const specs = selectPrograms(option, value);
    const source = specs.length ? 'build' : option === '--dispatch' ? 'published' : 'skip';
    console.log(`source=${source}`);
    console.log(`native_ids=${JSON.stringify(specs.map(pluginId))}`);
    console.log(`programs=${specs.map(s => s.program).join(' ')}`);
  } else {
    if (option !== undefined && option !== '--plugins') throw new Error('Expected --plugins <json>');
    const specs = option ? programsFor(JSON.parse(value)) : PROGRAM_SPECS;
    if (!specs.length) throw new Error('No native plugins selected for assembly');
    assemblePrograms(command, 'plugins', specs);
  }
}
