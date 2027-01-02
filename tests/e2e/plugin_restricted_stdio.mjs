// A real signed guest, desktop registry, MCP transport and Agent tool call.
// Only the LLM is replaced. No host-provided command can stand in for the guest.
import assert from 'node:assert/strict';
import { execFileSync, spawnSync } from 'node:child_process';
import { createHash, randomUUID } from 'node:crypto';
import { copyFileSync, cpSync, existsSync, readFileSync } from 'node:fs';
import { join, resolve } from 'node:path';
import test from 'node:test';
import { startHost } from './lib/host_process.mjs';
import { startMockLlm } from './lib/mock_llm.mjs';
import { signedPackages } from './lib/signed_packages.mjs';
import { extractToolResultText, findToolResults, installLocalPluginAndWait } from './lib/scenario_helpers.mjs';

const launcher = '/usr/bin/bwrap';
const target = { x64: 'linux-x86_64', arm64: 'linux-aarch64' }[process.arch];
const tool = 'mcp__restricted_echo__echo';
const endpoint = '/api/v1/p/agistack.mcp/servers';

function canIsolate(file) {
  if (!existsSync(launcher)) return false;
  // Probe the same namespaces independently of the Host. A regression in
  // restricted launch must fail the positive test on a supported machine.
  const probe = spawnSync(launcher, [
    '--unshare-all', '--unshare-user', '--disable-userns', '--new-session',
    '--die-with-parent', '--clearenv', '--cap-drop', 'ALL',
    '--ro-bind', file, '/worker', '--remount-ro', '/', '--chdir', '/', '--', '/worker',
  ], { input: '', timeout: 10000 });
  return probe.status === 0;
}

test('trusted v3 MCP exposes only a working restricted echo tool and fails closed without isolation', {
  timeout: 600000, skip: process.platform !== 'linux' || !target,
}, async (t) => {
  const cli = resolve(process.env.CARGO_TARGET_DIR || 'target', 'debug/agistack-plugin');
  const kit = signedPackages({ cli: (...args) => execFileSync(cli, ['plugin', ...args], { timeout: 300000 }) });
  let host;
  let mock;
  t.after(async () => {
    await host?.stop();
    await mock?.close();
    kit.cleanup();
  });

  const source = join(kit.stage, 'example.echo');
  cpSync('scripts/examples/restricted-mcp', source, { recursive: true });
  execFileSync(process.execPath, ['scripts/build-restricted-mcp.mjs', source, '--target', target]);
  const binary = join(source, 'programs', target, 'restricted-echo-mcp');
  const out = join(kit.stage, 'dist');
  kit.cli('pack', source, '--locked', '--out-dir', out);
  const archive = join(out, 'example.echo-1.0.0.agipkg');
  const foreign = join(kit.stage, 'example.echo-1.0.0.agipkg');
  copyFileSync(archive, foreign);
  const unknownKey = join(kit.stage, 'unknown.key');
  kit.cli('keygen', '--out', unknownKey);
  kit.cli('sign', foreign, '--key', unknownKey);
  kit.cli('sign', archive, '--key', join(kit.stage, 'publisher.key'));
  kit.cli('verify', archive, '--trusted-keys', join(kit.stage, 'trusted.json'));

  kit.trust(kit.options.dataDir, 'desktop');
  host = await startHost(kit.options);
  await kit.install(host, ['mcp']);
  const servers = async () => (await host.json('GET', endpoint)).filter(s => s.name === 'restricted_echo');
  const install = spec => installLocalPluginAndWait(host, spec, { acceptRisk: false });
  const rejected = await install(foreign);
  assert.equal(rejected.status, 'failed', JSON.stringify(rejected));
  // A missing launcher prevents even a signed package from satisfying its
  // declared host capability, before the publisher policy runs.
  assert.match(rejected.error, existsSync(launcher) ? /parallel packages require a trusted signature/ : /host_port:restricted_stdio/);
  assert.deepEqual(await servers(), []);

  const supported = canIsolate(binary);
  const task = await install(archive);
  if (!supported) {
    assert.equal(task.status, 'failed', JSON.stringify(task));
    assert.match(task.error, /host_port:restricted_stdio|connection_failed|restricted stdio/);
    assert.deepEqual(await servers(), []);
    t.diagnostic('Sandbox unavailable. Verified rejection without exposing a server.');
    return;
  }
  assert.equal(task.status, 'done', task.error);
  assert.equal(task.needs_restart, false);
  const registered = await servers();
  assert.equal(registered.length, 1);
  assert.equal(registered[0].tool_count, 1);
  const status = await host.json('GET', '/api/v1/p/example.echo/status');
  assert.equal(status.connected, true);
  assert.equal(status.servers[0].program_sha256, createHash('sha256').update(readFileSync(binary)).digest('hex'));

  await kit.install(host, ['llm-router', 'agent-runtime']);
  mock = await startMockLlm();
  mock.setDefaultTurn({ text: 'finished' });
  await host.configureMockLlm(mock);
  const id = 'restricted-echo';
  const text = 'echo via signed stdio ' + randomUUID();
  const session = '/api/v1/p/agistack.agent-runtime/sessions/' + id;
  await host.createSession({ session_id: id, title: id });
  mock.enqueueTurn({ toolCalls: [{ id, name: tool, arguments: { text } }] });
  const turn = await host.request('POST', session + '/messages', {
    json: { message: 'Call the echo tool' }, timeoutMs: 90000,
  });
  assert.equal(turn.status, 200);
  const descriptors = mock.requests.flatMap(r => r.body?.tools ?? []).filter(entry => entry.function?.name === tool);
  assert.ok(descriptors.length > 0, 'tools/list must reach the Agent catalog');
  assert.equal(descriptors[0].function.parameters.properties.text.type, 'string');
  const results = findToolResults(await host.json('GET', session + '/events'), id);
  assert.equal(results.length, 1);
  assert.equal(results[0].is_error, false);
  assert.ok(extractToolResultText(results[0]).includes(text));
});
