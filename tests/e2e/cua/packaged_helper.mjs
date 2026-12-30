// A real signed host/guest/helper round trip with a disposable Desktop profile.
// Read capabilities only. Never request a grant, open Settings, or send input.
import assert from 'node:assert/strict';
import { join } from 'node:path';
import test from 'node:test';

import { startHost } from '../lib/host_process.mjs';
import { signedPackages } from '../lib/signed_packages.mjs';

test('signed CUA supplies a native helper on installation and cold restore', {timeout:300000}, async t => {
  const kit = signedPackages();
  let host;
  t.after(async () => {
    await host?.stop();
    kit.cleanup();
  });
  kit.options.env.AGISTACK_CUA_HELPER_BIN = undefined;
  host = await startHost(kit.options);
  await kit.install(host, ['cua']);
  async function checkCapabilities() {
    const status = await host.json('GET', '/api/v1/p/agistack.cua/access/system');
    assert.equal(status.helper_available, true, status.helper_error);
    assert.equal(status.supports_system_input, false);
    assert.notEqual(status.platform, 'unsupported');
  }
  await checkCapabilities();
  await host.stop({keepDirs:true});
  // A leftover development override must never replace the packaged helper.
  kit.options.env.AGISTACK_CUA_HELPER_BIN = join(kit.stage, 'nonexistent');
  host = await startHost(kit.options);
  await checkCapabilities();
});
