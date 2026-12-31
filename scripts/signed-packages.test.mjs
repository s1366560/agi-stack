import assert from 'node:assert/strict';
import {mkdirSync, mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync} from 'node:fs';
import {tmpdir} from 'node:os';
import {dirname, join} from 'node:path';
import test from 'node:test';
import {signedPackages} from '../tests/e2e/lib/signed_packages.mjs';

function fixture(t) {
  const cache = mkdtempSync(join(tmpdir(), 'unsigned-packages-'));
  t.after(() => rmSync(cache, {recursive:true, force:true}));
  const calls = [];
  function cli(command, file, ...args) {
    calls.push(command);
    if (command === 'keygen') {
      writeFileSync(join(dirname(args[0]), 'publisher.pub'), dirname(args[0]));
    } else if (command === 'pack') {
      const target = join(args.at(-1), 'plugin-1.0.0.agipkg');
      writeFileSync(target, args.includes('--prebuilt') ? 'prebuilt' : file);
    } else if (command === 'sign') {
      assert.equal(args[0], '--key');
      writeFileSync(file, readFileSync(file, 'utf8') + ' signed by ' + dirname(args[1]));
    } else if (command === 'verify') {
      assert.equal(args[0], '--trusted-keys');
      const [trusted] = JSON.parse(readFileSync(args[1], 'utf8'));
      assert.ok(readFileSync(file, 'utf8').endsWith(' signed by ' + trusted));
    } else {
      assert.fail('Unexpected plugin command ' + command);
    }
  }
  function kit(options = {}) {
    const publisher = signedPackages({cli, unsignedCache:cache, ...options});
    t.after(publisher.cleanup);
    return publisher;
  }
  return {kit, calls, cache, cli};
}

test('only the unsigned build is shared across publishers', t => {
  const {kit, calls, cache} = fixture(t);
  const first = kit();
  const pkg = first.pack('llm-router');
  assert.equal(first.pack('llm-router'), pkg);
  const original = readFileSync(pkg, 'utf8');
  const second = kit();
  const other = second.pack('llm-router');
  assert.notEqual(readFileSync(other, 'utf8'), original);
  assert.equal(readFileSync(pkg, 'utf8'), original);
  assert.deepEqual(calls, ['keygen', 'pack', 'sign', 'verify', 'keygen', 'sign', 'verify']);
  assert.equal(readdirSync(cache).length, 1);
});

test('variants, prebuilt input and uncached runs build independently', t => {
  const {kit, calls, cache} = fixture(t);
  const publisher = kit();
  const variant = join(publisher.stage, 'llm-router');
  mkdirSync(variant);
  publisher.pack('llm-router', variant);
  publisher.pack('llm-router', variant, {cacheKey:'modified'});
  publisher.pack('llm-router', undefined, {cacheKey:'override'});
  publisher.pack('generated-fixture');
  publisher.pack('nested/fixture');
  publisher.pack('llm-router', undefined, {});
  const prebuilt = publisher.pack('llm-router', undefined, {prebuilt:true});
  assert.match(readFileSync(prebuilt, 'utf8'), /^prebuilt /);
  kit({unsignedCache:''}).pack('llm-router');
  assert.equal(calls.filter(cmd => cmd === 'pack').length, 8);
  assert.deepEqual(readdirSync(cache), []);
});

test('failed builds leave no archive for another publisher to sign', t => {
  const {kit, cache, cli} = fixture(t);
  const broken = kit({cli(command, ...args) {
    cli(command, ...args);
    if (command === 'pack') throw new Error('failed build');
  }});
  assert.throws(() => broken.pack('llm-router'), /failed build/);
  assert.deepEqual(readdirSync(cache), []);
  kit().pack('llm-router');
});

test('a simultaneous cold build only publishes complete unsigned bytes', t => {
  const {kit, cache, cli} = fixture(t);
  const competing = kit();
  const publisher = kit({cli(command, ...args) {
    cli(command, ...args);
    if (command === 'pack') {
      writeFileSync(join(args.at(-1), 'plugin-1.0.0.agipkg'), 'pending');
      const winner = competing.pack('llm-router');
      assert.doesNotMatch(readFileSync(winner, 'utf8'), /pending/);
    }
  }});
  const pkg = publisher.pack('llm-router');
  assert.doesNotMatch(readFileSync(pkg, 'utf8'), /pending/);
  assert.deepEqual(readdirSync(cache), ['llm-router']);
  const unsigned = join(cache, 'llm-router', 'plugin-1.0.0.agipkg');
  assert.doesNotMatch(readFileSync(unsigned, 'utf8'), /signed by/);
});

test('cross-process lock avoids duplicate builds and recovers stale locks', async t => {
  const {execFile} = await import('node:child_process');
  const {promisify} = await import('node:util');
  const execFileAsync = promisify(execFile);
  const {kit, cache} = fixture(t);

  // Stale lock belonging to a non-existent PID is cleaned up automatically.
  writeFileSync(join(cache, '.lock-llm-router'), '999999999');
  const recovered = kit().pack('llm-router');
  assert.ok(readFileSync(recovered, 'utf8').includes('signed by'));
  assert.deepEqual(readdirSync(cache), ['llm-router']);

  // Two separate processes racing on the same cold plugin invoke pack only once.
  rmSync(join(cache, 'llm-router'), {recursive: true, force: true});
  const counterFile = join(cache, '..', 'pack-count.log');
  rmSync(counterFile, {force: true});
  t.after(() => rmSync(counterFile, {force: true}));
  const workerScript = `
    import {appendFileSync, readFileSync, writeFileSync} from 'node:fs';
    import {dirname, join} from 'node:path';
    import {signedPackages} from './tests/e2e/lib/signed_packages.mjs';
    const cache = process.env.TEST_CACHE;
    const counter = process.env.TEST_COUNTER;
    const kit = signedPackages({
      unsignedCache: cache,
      cli(command, file, ...args) {
        if (command === 'keygen') {
          writeFileSync(join(dirname(args[0]), 'publisher.pub'), dirname(args[0]));
        } else if (command === 'pack') {
          appendFileSync(counter, String(process.pid) + '\\n');
          Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 250);
          writeFileSync(join(args.at(-1), 'plugin-1.0.0.agipkg'), file);
        } else if (command === 'sign') {
          writeFileSync(file, readFileSync(file, 'utf8') + ' signed by ' + dirname(args[1]));
        } else if (command === 'verify') {
          const [trusted] = JSON.parse(readFileSync(args[1], 'utf8'));
          if (!readFileSync(file, 'utf8').endsWith(' signed by ' + trusted)) throw new Error('bad sig');
        }
      },
    });
    const pkg = kit.pack('llm-router');
    process.stdout.write(readFileSync(pkg, 'utf8'));
    kit.cleanup();
  `;
  const env = {...process.env, TEST_CACHE: cache, TEST_COUNTER: counterFile};
  const [a, b] = await Promise.all([
    execFileAsync(process.execPath, ['--input-type=module', '-e', workerScript], {env}),
    execFileAsync(process.execPath, ['--input-type=module', '-e', workerScript], {env}),
  ]);
  const packRuns = readFileSync(counterFile, 'utf8').trim().split('\n').filter(Boolean);
  assert.equal(packRuns.length, 1, 'only one worker process should build the unsigned package');
  assert.notEqual(a.stdout, b.stdout, 'each publisher must still sign with its own key');
  assert.deepEqual(readdirSync(cache), ['llm-router']);
});

test('packAll packs distinct plugins with bounded concurrency and preserves order', async t => {
  const {kit, cache, cli} = fixture(t);
  let active = 0;
  let peak = 0;
  const publisher = kit({
    cli,
    async cliAsync(command, ...args) {
      if (command === 'pack') {
        active += 1;
        peak = Math.max(peak, active);
        await new Promise(resolveTimer => setTimeout(resolveTimer, 40));
        active -= 1;
      }
      return cli(command, ...args);
    },
  });
  const ids = ['llm-router', 'agent-runtime', 'plan-todo', 'deliverables', 'observability'];
  const paths = await publisher.packAll(ids, {concurrency: 2});
  assert.equal(paths.length, ids.length);
  assert.equal(peak, 2);
  for (let i = 0; i < ids.length; i += 1) {
    assert.ok(readFileSync(paths[i], 'utf8').includes('agistack.' + ids[i]));
  }
  assert.equal(readdirSync(cache).length, ids.length);
});

test('a CUA fixture binary is isolated from the unsigned checkout cache and other publishers', async t => {
  const {kit, cache} = fixture(t);
  for (const method of ['packAsync', 'pack']) {
    const publisher = kit();
    const helper = join(publisher.stage, 'fixture');
    publisher.options.env.AGISTACK_CUA_HELPER_BIN = helper;
    writeFileSync(helper, method);
    const pkg = await publisher[method]('cua');
    const dir = readFileSync(pkg, 'utf8').split(' signed by ')[0];
    const programs = join(dir, 'programs');
    const [target] = readdirSync(programs);
    const [binary] = readdirSync(join(programs, target));
    assert.match(binary, /^agistack-cua-helper(?:\.exe)?$/);
    assert.equal(readFileSync(join(programs, target, binary), 'utf8'), method);
    assert.deepEqual(readdirSync(cache), []);
  }
});

test('stream and checkpoint fixtures keep v2 services isolated from v3 signed builds', async t => {
  const {streamPackages} = await import('../tests/e2e/lib/stream_upgrade.mjs');
  const {serialReleases} = await import('../tests/e2e/lib/agent_upgrade.mjs');
  const {kit, cli, cache} = fixture(t);
  const built = [];
  const publisher = kit({cli(command, file, ...args) {
    if (command === 'pack') {
      const source = name => readFileSync(join(file, name), 'utf8');
      const manifest = source('agistack-plugin.toml');
      const version = text => text.match(/^version = "([^"]+)"$/m)?.[1];
      const cargo = source('backend/Cargo.toml');
      assert.equal(version(cargo), version(manifest));
      if (cargo.includes('[workspace]')) {
        const section = text => text.split(/(?=^\[)/m).find(block => block.startsWith('[profile.release]'))
          ?.split(/\r?\n/).filter(line => line.trim() && !line.trim().startsWith('#'));
        const expected = section(readFileSync(new URL('../Cargo.toml', import.meta.url), 'utf8'));
        assert.ok(expected?.length > 1);
        assert.deepEqual(section(cargo), expected);
        assert.doesNotMatch(cargo, /\[profile\.release\.package\./);
      }
      built.push({manifest, guest:source('backend/src/guest.rs')});
    }
    cli(command, file, ...args);
  }});
  await streamPackages(publisher, {legacy:true});
  serialReleases(publisher);
  assert.deepEqual(readdirSync(cache).sort(), ['agent-runtime', 'llm-router']);
  assert.equal(built.length, 9);
  const services = built.filter(row => row.manifest.includes('event:request:host.service.'));
  assert.equal(services.length, 5);
  for (const {manifest, guest} of services) {
    assert.doesNotMatch(manifest, /\[delivery\]|host_port:|parallel = true/);
    assert.match(manifest, /\[compatibility.service_contracts\]/);
    assert.match(guest, /delegate_service!|__agistack_service_v1_agent-runtime/);
    if (manifest.includes('id = "agistack.agent-runtime"')) {
      if (manifest.includes('version = "0.2.6"')) {
        assert.match(manifest, /agent-runtime = "\^1\.0\.0"/);
        assert.doesNotMatch(manifest, /cua\.permission\.(check|review)/);
      } else {
        assert.match(manifest, /agent-runtime = "\^1\.2\.0"/);
        assert.match(manifest, /"event:request:cua\.permission\.review"/);
      }
    }
  }
  assert.equal(services.filter(row => row.guest.includes('injected activation fault')).length, 1);
  for (const {manifest} of built.filter(row => !services.includes(row))) {
    assert.match(manifest, /schema_version = "3.0"/);
    assert.match(manifest, /host_port:(harness|model_provider):v1/);
    if (manifest.includes('host_port:harness:v1')) {
      assert.match(manifest, /"event:request:cua\.permission\.review"/);
    }
  }
});

test('explicit pack budget extends only cold builds, lock waits and release test deadlines', async () => {
  const {packTimeout, releaseTimeout} = await import('../tests/e2e/lib/signed_packages.mjs');
  for (const value of ['', 'abc', '0', '-1', '12junk', '2147483648']) {
    assert.equal(packTimeout('pack', value), 300_000);
    assert.equal(releaseTimeout(600_000, 4, value), 600_000);
  }
  assert.equal(packTimeout('pack', '900000'), 900_000);
  assert.equal(packTimeout('sign', '900000'), 300_000);
  assert.equal(releaseTimeout(600_000, 4, '900000'), 3_000_000);
  assert.equal(releaseTimeout(600_000, 4, '1'), 600_000);
  assert.equal(releaseTimeout(600_000, 4, '2147483647'), 2_147_483_647);
});

test('checkout releases reuse only unmodified first versions', async t => {
  const {release} = await import('../tests/e2e/lib/stream_upgrade.mjs');
  const {kit, cache, calls} = fixture(t);
  const ids = ['bot', 'bot-agent-bridge', 'bot-acp', 'rightbar'];
  for (const id of ids) {
    release(kit(), id, [], false);
    release(kit(), id, [], false);
  }
  assert.deepEqual(readdirSync(cache).sort(), [...ids].sort());
  assert.equal(calls.filter(call => call === 'pack').length, ids.length * 3);
  release(kit(), 'bot', [], false, {firstManifest:source => source + '\n# variant\n'});
  assert.equal(calls.filter(call => call === 'pack').length, ids.length * 3 + 2);
});

test('CUA helper overrides stay private even when install and release use the same publisher', async t => {
  const {release} = await import('../tests/e2e/lib/stream_upgrade.mjs');
  const {kit, cache} = fixture(t);
  const publisher = kit();
  const helper = join(publisher.stage, 'helper');
  writeFileSync(helper, 'dedicated binary');
  publisher.options.env.AGISTACK_CUA_HELPER_BIN = helper;
  const installed = publisher.pack('cua');
  const [one, two] = release(publisher, 'cua', [], false);
  for (const pkg of [installed, one, two]) {
    const programs = join(readFileSync(pkg, 'utf8').split(' signed by ')[0], 'programs');
    const [target] = readdirSync(programs);
    const [binary] = readdirSync(join(programs, target));
    assert.equal(readFileSync(join(programs, target, binary), 'utf8'), 'dedicated binary');
  }
  assert.deepEqual(readdirSync(cache), []);
});
