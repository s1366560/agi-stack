import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import { mkdtempSync, readFileSync, readdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import test from 'node:test';

const script = resolve(import.meta.dirname, '../apps/cua-helper/macos/sign-release.sh');

// Exercise the publisher with fake tools. Do not touch the developer's keychain.
function publish(t, fail = '') {
  const root = mkdtempSync(join(tmpdir(), 'cua-signing-'));
  t.after(() => rmSync(root, { recursive: true, force: true }));
  const install = (name, body) => writeFileSync(join(root, name),
    '#!/bin/bash\nset -eu\n' + body + '\n', { mode: 0o700 });
  install('security', `
    echo "$1" >> "$RUNNER_TEMP/events"
    case "$1" in
      list-keychains)
        if [ "$#" = 3 ]; then
          echo '    "/original/login.keychain-db"'
          echo '    "/original/Build Signing.keychain-db"'
        else
          shift 4
          printf '%s\\n' "$@" > "$RUNNER_TEMP/search-list"
        fi ;;
      import)
        [ "$FAIL" != import ] || exit 27
        grep -Fxq "$4" "$RUNNER_TEMP/search-list" ;;
      find-identity) printf '  1) %040d "Developer ID Application: Test"\\n' 1 ;;
    esac
  `);
  install('codesign', `
    if [ "$1" = --verify ]; then echo verify >> "$RUNNER_TEMP/events"; exit 0; fi
    echo sign >> "$RUNNER_TEMP/events"
    chain=$(head -1 "$RUNNER_TEMP/search-list")
    [[ "$chain" = "$RUNNER_TEMP"/cua-sign.*/*.keychain-db ]]
    [[ " $* " = *" --keychain $chain "* ]]
    [ "$FAIL" != sign ] || exit 28
  `);
  install('base64', 'cat');
  install('ditto', 'true');
  install('xcrun', 'echo submit >> "$RUNNER_TEMP/events"');
  install('plutil', 'echo Accepted');
  const result = spawnSync('/bin/bash', [script, join(root, 'helper')], {
    encoding: 'utf8',
    env: {
      PATH: root + ':/usr/bin:/bin', RUNNER_TEMP: root, FAIL: fail,
      APPLE_CERT_B64: 'fixture-cert', APPLE_CERT_PASSWORD: 'fixture-pass',
      APPLE_API_KEY_B64: 'fixture-api', APPLE_API_KEY_ID: 'fixture-id', APPLE_API_ISSUER: 'fixture-issuer',
    },
  });
  assert.doesNotMatch(result.stdout + result.stderr, /fixture-/);
  assert.ok(!readdirSync(root).some(name => name.startsWith('cua-sign.')));
  assert.equal(readFileSync(join(root, 'search-list'), 'utf8'),
    '/original/login.keychain-db\n/original/Build Signing.keychain-db\n');
  const events = readFileSync(join(root, 'events'), 'utf8').trim().split('\n');
  assert.deepEqual(events.slice(-2), ['list-keychains', 'delete-keychain']);
  return { status: result.status, events };
}

test('CUA helper publishes using an isolated signing identity and restores the search list', t => {
  const result = publish(t);
  assert.equal(result.status, 0);
  assert.deepEqual(result.events.slice(-5), ['sign', 'verify', 'submit', 'list-keychains', 'delete-keychain']);
});

for (const [stage, status] of [['import', 27], ['sign', 28]]) {
  test(`CUA helper restores the keychains after ${stage} fails and skips notarization`, t => {
    const result = publish(t, stage);
    assert.equal(result.status, status);
    assert.ok(!result.events.includes('submit'));
  });
}
