// Build on a machine matching the target OS, CPU and libc. The model gateway
// and disposable data directory are supplied only at evaluation time.
import { execFileSync } from 'node:child_process';
import { chmodSync, copyFileSync, mkdirSync } from 'node:fs';
import { join, resolve } from 'node:path';
import { assertBinaryExists, REPO_ROOT } from '../../tests/e2e/lib/env.mjs';
import { signedPackages } from '../../tests/e2e/lib/signed_packages.mjs';

delete process.env.DEEPSEEK_API_KEY;
const output = resolve(process.argv[2] ?? join(REPO_ROOT, 'target', 'agistack-eval'));
process.chdir(REPO_ROOT);
const source = assertBinaryExists('host');
const binary = join(output, 'agistack-host');
if (source === binary) throw new Error('Use a separate bundle directory');
const plugins = ['llm-router', 'agent-runtime', 'tools-workspace'];
const kit = signedPackages();
try {
  const packages = await kit.packAll(plugins);
  mkdirSync(output, { recursive: true });
  copyFileSync(source, binary);
  if (process.platform === 'linux') execFileSync('strip', ['--strip-debug', binary]);
  chmodSync(binary, 0o755);
  for (const [index, id] of plugins.entries()) {
    copyFileSync(packages[index], join(output, `agistack.${id}.agipkg`));
  }
  const publicKeys = kit.trust(kit.options.dataDir, 'headless');
  copyFileSync(publicKeys, join(output, 'trusted_publishers.json'));
  console.log(output);
} finally {
  kit.cleanup();
}
