// Assemble native CI outputs before the host CLI chunks, hashes and signs them.
import { copyFileSync, lstatSync, mkdirSync, readFileSync } from 'node:fs';
import { join } from 'node:path';
import { fileURLToPath } from 'node:url';

export const MIB = 1024 * 1024;
export const MCP_MAX_BYTES = 48 * MIB;
export const COMPANION_MAX_BYTES = 9 * MIB;
export const COMPANION_SUM_MAX_BYTES = 54 * MIB;
export const ARCHIVE_MAX_BYTES = 64 * MIB;

export const PROGRAM_SPECS = Object.freeze([
  Object.freeze({ plugin: 'browser', program: 'agistack-browser-mcp', kind: 'mcp' }),
  Object.freeze({ plugin: 'lsp', program: 'agistack-lsp-mcp', kind: 'mcp' }),
  Object.freeze({ plugin: 'opensky', program: 'agistack-opensky-ui', kind: 'companion' }),
]);

const targets = ['linux', 'macos', 'windows'].flatMap((system) =>
  ['x86_64', 'aarch64'].map((arch) => `${system}-${arch}`),
);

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
    if (kind === 'companion') checkCompanionSizes(sizes);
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
  assemblePrograms(process.argv[2], 'plugins');
}
