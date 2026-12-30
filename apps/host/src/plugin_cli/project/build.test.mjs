import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, toNamespacedPath } from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

test('the embedded Node compiler accepts Rust-canonicalized paths for the router UI', t => {
  const sdk = fileURLToPath(new URL('../../../../../', import.meta.url));
  const dir = join(sdk, 'plugins/agistack.llm-router');
  const stage = mkdtempSync(join(tmpdir(), 'plugin stage '));
  t.after(() => rmSync(stage, { recursive: true, force: true }));
  const source = readFileSync(new URL('build.mjs', import.meta.url), 'utf8');
  // Match toolchain.rs exactly, including verbatim paths on Windows.
  execFileSync(process.execPath, [
    '--experimental-import-meta-resolve', '--input-type=module', '--eval', source, '--',
    toNamespacedPath(dir), toNamespacedPath(stage), 'ui', toNamespacedPath(sdk),
    'agistack.llm-router', '0.0.0', '[]',
  ], { cwd: dir });
  const output = join(stage, 'ui');
  const maps = readdirSync(output, { recursive: true }).filter(file => file.endsWith('.map'));
  assert.ok(maps.length > 0);
  for (const file of maps) {
    const { sources } = JSON.parse(readFileSync(join(output, file), 'utf8'));
    for (const source of sources) {
      assert.doesNotMatch(source, /^(?:[a-z]:|[\\/]|\.{2}\/)/i);
    }
  }
});
