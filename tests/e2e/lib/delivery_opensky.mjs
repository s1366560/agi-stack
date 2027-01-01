// Observe the same control preference that the text guest includes in its
// system prompt through the runtime skill. No display or microphone required.
import assert from 'node:assert/strict';
import {readFileSync, writeFileSync} from 'node:fs';
import {join} from 'node:path';
import {setTimeout as delay} from 'node:timers/promises';

const original = 'Prefer single-use `click_control` refs when available';
const updated = 'Check the visible control name before using a single-use `click_control` ref';

export function patchOpensky(root) {
  const path = join(root, 'policy', 'text.rs');
  const source = readFileSync(path, 'utf8');
  assert.equal(source.split(original).length, 2, 'one control preference in the signed guest');
  writeFileSync(path, source.replace(original, updated));
}

export async function verifyOpensky(host, patched, auth) {
  const path = '/api/v1/p/agistack.skills-rules/skills/opensky-desktop';
  const expected = patched ? updated : original;
  // Published callbacks may still be registering the new runtime skill.
  const deadline = Date.now() + 10_000;
  for (;;) {
    const reply = await host.request('GET', path, {auth});
    const detail = reply.status === 200 ? JSON.parse(reply.text) : null;
    if (detail?.content?.includes(expected)) {
      assert.equal(detail.summary.source_scope, 'runtime:agistack.opensky');
      assert.deepEqual(detail.summary.allowed_tools, ['desktop']);
      assert.equal(detail.content.includes(patched ? original : updated), false);
      return;
    }
    assert.ok([200, 404].includes(reply.status), 'runtime skill returned HTTP ' + reply.status);
    assert.ok(Date.now() < deadline, 'expected the current Opensky control preference: ' + expected);
    await delay(200);
  }
}
