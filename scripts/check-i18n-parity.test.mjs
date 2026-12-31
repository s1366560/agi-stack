import assert from 'node:assert/strict';
import { mkdirSync, mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import test from 'node:test';
import { fileURLToPath } from 'node:url';

import {
  checkAdminWebLocales,
  checkNoHardcodedLocaleBranches,
  checkRustServerCatalog,
  checkWebDictionaries,
  extractPlaceholders,
  parseRustMessageTable,
  parseTsObjectLiteral,
  runAllI18nChecks,
} from './check-i18n-parity.mjs';

const REPO_ROOT = fileURLToPath(new URL('..', import.meta.url));

test('real workspace passes all i18n parity and hardcoded-locale checks', () => {
  const { ok, checks } = runAllI18nChecks(REPO_ROOT);
  for (const [name, result] of checks) {
    assert.equal(result.ok, true, `[${name}] failed: ${result.errors.join('; ')}`);
  }
  assert.equal(ok, true);
});

test('extractPlaceholders and parsers handle escaped strings and multiline values', () => {
  assert.deepEqual(extractPlaceholders('Limit {limit} for {dimension} ({limit})'), ['dimension', 'limit']);
  const ts = `
    export const sampleEn = {
      ...other,
      'a.b': 'Hello {name}!',
      "c.d":
        'Line with \\'quote\\' and {count}',
    };
  `;
  const parsedTs = parseTsObjectLiteral(ts, 'sampleEn');
  assert.equal(parsedTs.get('a.b'), 'Hello {name}!');
  assert.equal(parsedTs.get('c.d'), "Line with 'quote' and {count}");

  const rs = `
    match key {
      ServerMessageKey::Foo => "Wait {secs}s",
      ServerMessageKey::Bar =>
        "Invalid \\"{val}\\"",
    }
  `;
  const parsedRs = parseRustMessageTable(rs);
  assert.equal(parsedRs.get('Foo'), 'Wait {secs}s');
  assert.equal(parsedRs.get('Bar'), 'Invalid "{val}"');
});

test('detects missing keys, placeholder mismatches, and hardcoded locale regressions in fixtures', () => {
  const tmp = mkdtempSync(path.join(os.tmpdir(), 'agistack-i18n-check-'));
  try {
    // 1. admin-web fixture with placeholder mismatch + missing key
    mkdirSync(path.join(tmp, 'apps/admin-web/src/i18n/locales/en'), { recursive: true });
    mkdirSync(path.join(tmp, 'apps/admin-web/src/i18n/locales/zh-CN'), { recursive: true });
    writeFileSync(
      path.join(tmp, 'apps/admin-web/src/i18n/locales/en/common.json'),
      JSON.stringify({ greeting: 'Hi {name}', bye: 'Bye' }),
    );
    writeFileSync(
      path.join(tmp, 'apps/admin-web/src/i18n/locales/zh-CN/common.json'),
      JSON.stringify({ greeting: '你好 {wrong}' }),
    );
    const adminRes = checkAdminWebLocales(tmp);
    assert.equal(adminRes.ok, false);
    assert.ok(adminRes.errors.some((e) => e.includes('placeholder mismatch')));
    assert.ok(adminRes.errors.some((e) => e.includes("missing translation for key 'bye'")));

    // 2. web dictionary fixture with extra key
    mkdirSync(path.join(tmp, 'apps/web/src/i18n/dictionaries'), { recursive: true });
    writeFileSync(
      path.join(tmp, 'apps/web/src/i18n/dictionaries/en.ts'),
      "export const EN_DICTIONARY = { 'k1': 'One' } as const;\n",
    );
    writeFileSync(
      path.join(tmp, 'apps/web/src/i18n/dictionaries/zh-CN.ts'),
      "export const ZH_CN_DICTIONARY = { 'k1': '一', 'k2': '二' };\n",
    );
    const webRes = checkWebDictionaries(tmp);
    assert.equal(webRes.ok, false);
    assert.ok(webRes.errors.some((e) => e.includes("extra key 'k2'")));

    // 3. Rust catalog fixture with missing variant
    mkdirSync(path.join(tmp, 'crates/i18n/src'), { recursive: true });
    writeFileSync(
      path.join(tmp, 'crates/i18n/src/messages_en.rs'),
      'match k { ServerMessageKey::A => "a", ServerMessageKey::B => "b" }\n',
    );
    writeFileSync(
      path.join(tmp, 'crates/i18n/src/messages_zh_cn.rs'),
      'match k { ServerMessageKey::A => "甲" }\n',
    );
    const rustRes = checkRustServerCatalog(tmp);
    assert.equal(rustRes.ok, false);
    assert.ok(rustRes.errors.some((e) => e.includes("missing translation for key 'B'")));

    // 4. Hardcoded locale branch fixture
    mkdirSync(path.join(tmp, 'apps/web/src/host'), { recursive: true });
    writeFileSync(
      path.join(tmp, 'apps/web/src/host/Bad.tsx'),
      "export const x = (locale: string) => locale === 'zh-CN' ? '是' : 'Yes';\n",
    );
    writeFileSync(
      path.join(tmp, 'apps/web/src/host/Bad.test.tsx'),
      "export const ignored = (locale: string) => locale === 'zh-CN';\n",
    );
    const branchRes = checkNoHardcodedLocaleBranches(tmp);
    assert.equal(branchRes.ok, false);
    assert.equal(branchRes.errors.length, 1);
    assert.ok(branchRes.errors[0].includes('Bad.tsx'));
  } finally {
    rmSync(tmp, { recursive: true, force: true });
  }
});
