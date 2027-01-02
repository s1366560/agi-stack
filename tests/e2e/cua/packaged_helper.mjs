// A real signed host/guest/helper round trip with a disposable Desktop profile.
// Read capabilities only. Never request a grant, open Settings, or send input.
import assert from 'node:assert/strict';
import { join } from 'node:path';
import test from 'node:test';

import { startHost } from '../lib/host_process.mjs';
import { installLocalPluginAndWait } from '../lib/scenario_helpers.mjs';
import { release } from '../lib/stream_upgrade.mjs';
import { releaseTimeout, signedPackages } from '../lib/signed_packages.mjs';

test('signed CUA supplies a native helper on install, update, rollback and cold restore', {timeout:releaseTimeout(600000,3)}, async t => {
  const kit = signedPackages();
  let host;
  t.after(async () => {
    await host?.stop();
    kit.cleanup();
  });
  kit.options.env.AGISTACK_CUA_HELPER_BIN = undefined;
  const [, update] = release(kit, 'cua', [
    ['backend/src/guest.rs', 'host.resource_route(PORT, op).await', `
        let mut response = host.resource_route(PORT, op).await?;
        if op == "system_access" {
            response.headers.insert("x-cua-version".into(), "updated".into());
        }
        Ok(response)`],
  ], false);
  host = await startHost({...kit.options, skipDefaultPlugins: true});
  await kit.install(host, ['skills-rules', 'cua']);
  const pid = host.child.pid;
  const control = '/api/v1/plugins/agistack.cua';
  const current = () => host.json('GET', control + '/release');
  async function checkCapabilities(updated = false) {
    const result = await host.request('GET', '/api/v1/p/agistack.cua/access/system');
    assert.equal(result.status, 200, result.text);
    assert.equal(result.headers.get('x-cua-version'), updated ? 'updated' : null);
    const status = result.json;
    assert.equal(status.helper_available, true, status.helper_error);
    assert.equal(status.supports_system_input, false);
    assert.notEqual(status.platform, 'unsupported');
  }
  await checkCapabilities();
  const before = await current();
  const installed = await installLocalPluginAndWait(host, update, {acceptRisk:false});
  assert.equal(installed.status, 'done', installed.error);
  const after = await current();
  assert.equal(after.previous_artifact, before.artifact);
  assert.notEqual(after.artifact, before.artifact);
  await checkCapabilities(true);
  const job = await host.json('POST', control + '/rollback/' + after.revision, {json:{}});
  const result = await host.pollPluginTask(job.id);
  assert.equal(result.status, 'done', result.error);
  assert.equal((await current()).artifact, before.artifact);
  await checkCapabilities();
  assert.equal(host.child.pid, pid);
  await host.stop({keepDirs:true});
  // A leftover development override must never replace the packaged helper.
  kit.options.env.AGISTACK_CUA_HELPER_BIN = join(kit.stage, 'nonexistent');
  host = await startHost({...kit.options, skipDefaultPlugins:true});
  await checkCapabilities();
});
