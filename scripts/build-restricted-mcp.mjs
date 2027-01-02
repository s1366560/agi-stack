// Build Linux ELF guests before packing the project or loading a signing key.
import { execFileSync } from 'node:child_process';
import { copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';
import { LINUX_TARGETS, restrictedMcp, restrictedMcpError } from './plugin-governance/restricted-mcp.mjs';
import { parseToml } from './plugin-governance/toml.mjs';

export function checkStaticElf(bytes, target) {
  const invalid = () => { throw new Error(`Expected a static ELF executable for ${target}`); };
  if (bytes.length < 64 || bytes.readUInt32BE(0) !== 0x7f454c46 || bytes[4] !== 2 || bytes[5] !== 1
      || bytes.readUInt16LE(16) !== 2 || bytes.readUInt16LE(18) !== (target === 'linux-x86_64' ? 62 : 183)
      || bytes.readUInt16LE(54) !== 56) invalid();
  const table = Number(bytes.readBigUInt64LE(32));
  const count = bytes.readUInt16LE(56);
  if (!count || table + count * 56 > bytes.length) invalid();
  let executable = false;
  for (let i = 0; i < count; ++i) {
    const offset = table + i * 56;
    const type = bytes.readUInt32LE(offset);
    if (type === 2 || type === 3) invalid(); // PT_DYNAMIC or PT_INTERP
    if (type === 1 && (bytes.readUInt32LE(offset + 4) & 1)) executable = true;
  }
  if (!executable) invalid();
}

export function buildRestrictedMcp(project, { target, install = false, env = process.env } = {}) {
  const dir = resolve(project);
  const manifest = parseToml(readFileSync(join(dir, 'agistack-plugin.toml'), 'utf8'));
  const error = restrictedMcpError(manifest);
  if (error) throw new Error(error);
  if (!restrictedMcp(manifest)) return;
  const selected = target ? [target] : LINUX_TARGETS;
  if (selected.some(name => !LINUX_TARGETS.includes(name))) throw new Error('Unsupported restricted MCP target');
  const programs = join(dir, 'programs');
  if (existsSync(programs)) throw new Error(`Build in a clean checkout without stale binaries in ${programs}`);
  const cargo = join(dir, 'program', 'Cargo.toml');
  const bins = manifest.runtime.mcp_servers.map(s => s.program);
  const scratch = mkdtempSync(join(tmpdir(), 'restricted-build-'));
  try {
    const prepared = [];
    for (const name of selected) {
      const arch = name.slice('linux-'.length);
      const host = process.platform === 'linux' && arch === ({ x64: 'x86_64', arm64: 'aarch64' })[process.arch];
      const triple = arch + '-unknown-linux-' + (host && target ? 'gnu' : 'musl');
      const flags = ['-Ctarget-feature=+crt-static', '-Crelocation-model=static'];
      if (triple.endsWith('-musl')) flags.push('-Clinker=rust-lld');
      if (install) execFileSync('rustup', ['target', 'add', triple], { stdio: 'inherit', env });
      execFileSync('cargo', ['build', '--locked', '--release', '--manifest-path', cargo, '--target', triple,
        '--target-dir', scratch, ...bins.flatMap(bin => ['--bin', bin])], {
        stdio: 'inherit', env: { ...env, CARGO_ENCODED_RUSTFLAGS: flags.join('\x1f') },
      });
      for (const bin of bins) {
        const file = join(scratch, triple, 'release', bin);
        checkStaticElf(readFileSync(file), name);
        prepared.push({ file, name, bin });
      }
    }
    mkdirSync(programs);
    for (const name of selected) mkdirSync(join(programs, name));
    for (const { name, file, bin } of prepared) copyFileSync(file, join(programs, name, bin));
  } finally {
    rmSync(scratch, { recursive: true, force: true });
  }
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { values, positionals } = parseArgs({
    allowPositionals: true, options: { target: { type: 'string' }, install: { type: 'boolean' } },
  });
  if (positionals.length !== 1) throw new Error('Expected one plugin source directory');
  buildRestrictedMcp(positionals[0], values);
}
