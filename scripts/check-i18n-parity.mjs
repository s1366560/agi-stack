#!/usr/bin/env node
/**
 * CI i18n parity & regression gate for AGI Stack SaaS.
 *
 * Enforces:
 * 1. 100% namespace, key, non-empty value, and {placeholder} parity across
 *    apps/admin-web/src/i18n/locales/{en,zh-CN}/*.json (plus validation of any 3rd+ locales).
 * 2. 100% key, non-empty value, and {placeholder} parity across
 *    apps/web/src/i18n/dictionaries/{en,zh-CN}.ts and all sub-dictionary modules.
 * 3. 100% ServerMessageKey, non-empty template, and {placeholder} parity between
 *    crates/i18n/src/messages_en.rs and crates/i18n/src/messages_zh_cn.rs.
 * 4. Zero hardcoded locale branch regressions (`locale === 'zh-CN'`, `.startsWith('zh')`,
 *    `toLocaleString('en-US')`) in non-test source files under apps/admin-web/src/,
 *    apps/web/src/host/, and apps/web/src/i18n/timeFormat.ts.
 */
import { existsSync, readdirSync, readFileSync, statSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const REPO_ROOT = fileURLToPath(new URL('..', import.meta.url));

/** Extract sorted unique `{placeholder}` tokens from a message template. */
export function extractPlaceholders(template) {
  const tokens = new Set();
  const re = /\{([a-zA-Z0-9_.-]+)\}/g;
  for (const match of template.matchAll(re)) {
    tokens.add(match[1]);
  }
  return [...tokens].sort();
}

function unescapeStringLiteral(raw, quote) {
  let out = '';
  for (let i = 0; i < raw.length; i += 1) {
    const ch = raw[i];
    if (ch === '\\' && i + 1 < raw.length) {
      const next = raw[i + 1];
      if (next === 'n') out += '\n';
      else if (next === 't') out += '\t';
      else if (next === 'r') out += '\r';
      else if (next === quote || next === '\\') out += next;
      else out += next;
      i += 1;
    } else {
      out += ch;
    }
  }
  return out;
}

/**
 * Parse flat `'key': 'value'` or `"key": "value"` entries from an exported TypeScript object
 * literal starting at `export const <exportName>... = {`.
 */
export function parseTsObjectLiteral(source, exportName) {
  const startRe = new RegExp(`export\\s+const\\s+${exportName}\\b[^=]*=\\s*\\{`);
  const match = startRe.exec(source);
  if (!match) {
    throw new Error(`Could not locate exported object '${exportName}'`);
  }
  let idx = match.index + match[0].length;
  let depth = 1;
  let end = -1;
  while (idx < source.length && depth > 0) {
    const ch = source[idx];
    if (ch === '/' && source[idx + 1] === '/') {
      const nl = source.indexOf('\n', idx + 2);
      idx = nl === -1 ? source.length : nl + 1;
      continue;
    }
    if (ch === '/' && source[idx + 1] === '*') {
      const close = source.indexOf('*/', idx + 2);
      idx = close === -1 ? source.length : close + 2;
      continue;
    }
    if (ch === '\'' || ch === '"') {
      const q = ch;
      idx += 1;
      while (idx < source.length) {
        if (source[idx] === '\\') {
          idx += 2;
          continue;
        }
        if (source[idx] === q) {
          idx += 1;
          break;
        }
        idx += 1;
      }
      continue;
    }
    if (ch === '{') depth += 1;
    else if (ch === '}') {
      depth -= 1;
      if (depth === 0) {
        end = idx;
        break;
      }
    }
    idx += 1;
  }
  if (end === -1) {
    throw new Error(`Unterminated object literal for '${exportName}'`);
  }

  const body = source.slice(match.index + match[0].length, end);
  const entries = new Map();
  let pos = 0;

  const skipTrivia = () => {
    while (pos < body.length) {
      const c = body[pos];
      if (/\s|,/.test(c)) {
        pos += 1;
        continue;
      }
      if (c === '/' && body[pos + 1] === '/') {
        const nl = body.indexOf('\n', pos + 2);
        pos = nl === -1 ? body.length : nl + 1;
        continue;
      }
      if (c === '/' && body[pos + 1] === '*') {
        const close = body.indexOf('*/', pos + 2);
        pos = close === -1 ? body.length : close + 2;
        continue;
      }
      break;
    }
  };

  const readString = () => {
    const q = body[pos];
    if (q !== '\'' && q !== '"') return null;
    pos += 1;
    const start = pos;
    while (pos < body.length) {
      if (body[pos] === '\\') {
        pos += 2;
        continue;
      }
      if (body[pos] === q) {
        const raw = body.slice(start, pos);
        pos += 1;
        return unescapeStringLiteral(raw, q);
      }
      pos += 1;
    }
    throw new Error(`Unterminated string literal inside '${exportName}'`);
  };

  while (pos < body.length) {
    skipTrivia();
    if (pos >= body.length) break;
    if (body.startsWith('...', pos)) {
      // Skip spread expressions (`...subDict,`)
      pos += 3;
      while (pos < body.length && body[pos] !== ',' && body[pos] !== '\n') pos += 1;
      continue;
    }
    const key = readString();
    if (key === null) {
      // Advance past unexpected identifier tokens safely
      while (pos < body.length && body[pos] !== ',' && body[pos] !== '\n') pos += 1;
      continue;
    }
    skipTrivia();
    if (body[pos] !== ':') {
      throw new Error(`Expected ':' after key '${key}' in '${exportName}'`);
    }
    pos += 1;
    skipTrivia();
    const val = readString();
    if (val === null) {
      throw new Error(`Expected string literal value for key '${key}' in '${exportName}'`);
    }
    entries.set(key, val);
  }
  return entries;
}

/** Parse `ServerMessageKey::Variant => "..."` arms from a Rust message table file. */
export function parseRustMessageTable(source) {
  const entries = new Map();
  const re = /ServerMessageKey::([A-Za-z0-9_]+)\s*=>\s*"((?:\\.|[^"\\])*)"/g;
  for (const match of source.matchAll(re)) {
    const [, variant, rawVal] = match;
    entries.set(variant, unescapeStringLiteral(rawVal, '"'));
  }
  return entries;
}

function compareDictionaries(label, enMap, targetMap, errors, { requireFullKeys = true } = {}) {
  for (const [key, enVal] of enMap.entries()) {
    if (typeof enVal !== 'string' || enVal.trim().length === 0) {
      errors.push(`[${label}] empty English value for key '${key}'`);
    }
    if (!targetMap.has(key)) {
      if (requireFullKeys) {
        errors.push(`[${label}] missing translation for key '${key}'`);
      }
      continue;
    }
    const targetVal = targetMap.get(key);
    if (typeof targetVal !== 'string' || targetVal.trim().length === 0) {
      errors.push(`[${label}] empty translation value for key '${key}'`);
      continue;
    }
    const enPh = extractPlaceholders(enVal);
    const targetPh = extractPlaceholders(targetVal);
    if (JSON.stringify(enPh) !== JSON.stringify(targetPh)) {
      errors.push(
        `[${label}] placeholder mismatch for key '${key}': en={${enPh.join(',')}} vs target={${targetPh.join(',')}}`,
      );
    }
  }
  for (const key of targetMap.keys()) {
    if (!enMap.has(key)) {
      errors.push(`[${label}] extra key '${key}' not present in English source`);
    }
  }
}

export function checkAdminWebLocales(repoRoot) {
  const errors = [];
  const localesDir = path.join(repoRoot, 'apps/admin-web/src/i18n/locales');
  const enDir = path.join(localesDir, 'en');
  const zhDir = path.join(localesDir, 'zh-CN');
  if (!existsSync(enDir) || !existsSync(zhDir)) {
    return { ok: false, errors: ['Missing apps/admin-web/src/i18n/locales/{en,zh-CN} directories'], summary: '' };
  }

  const enFiles = readdirSync(enDir).filter((f) => f.endsWith('.json')).sort();
  const zhFiles = readdirSync(zhDir).filter((f) => f.endsWith('.json')).sort();
  if (JSON.stringify(enFiles) !== JSON.stringify(zhFiles)) {
    errors.push(`admin-web namespace mismatch: en=[${enFiles.join(',')}] vs zh-CN=[${zhFiles.join(',')}]`);
  }

  const enByNs = new Map();
  let totalKeys = 0;
  for (const file of enFiles) {
    let enJson;
    try {
      enJson = JSON.parse(readFileSync(path.join(enDir, file), 'utf8'));
    } catch (err) {
      errors.push(`[admin-web/en/${file}] invalid JSON: ${err.message}`);
      continue;
    }
    const enMap = new Map(Object.entries(enJson));
    enByNs.set(file, enMap);
    totalKeys += enMap.size;

    const zhPath = path.join(zhDir, file);
    if (!existsSync(zhPath)) continue;
    let zhJson;
    try {
      zhJson = JSON.parse(readFileSync(zhPath, 'utf8'));
    } catch (err) {
      errors.push(`[admin-web/zh-CN/${file}] invalid JSON: ${err.message}`);
      continue;
    }
    compareDictionaries(`admin-web/${file}`, enMap, new Map(Object.entries(zhJson)), errors, {
      requireFullKeys: true,
    });
  }

  // Validate any additional 3rd+ locale directories (optional partial packs, strict JSON + placeholders).
  for (const entry of readdirSync(localesDir)) {
    if (entry === 'en' || entry === 'zh-CN') continue;
    const dirPath = path.join(localesDir, entry);
    if (!statSync(dirPath).isDirectory()) continue;
    for (const file of readdirSync(dirPath).filter((f) => f.endsWith('.json'))) {
      const enMap = enByNs.get(file);
      if (!enMap) {
        errors.push(`[admin-web/${entry}/${file}] unknown namespace not present in en/`);
        continue;
      }
      try {
        const json = JSON.parse(readFileSync(path.join(dirPath, file), 'utf8'));
        compareDictionaries(`admin-web/${entry}/${file}`, enMap, new Map(Object.entries(json)), errors, {
          requireFullKeys: false,
        });
      } catch (err) {
        errors.push(`[admin-web/${entry}/${file}] invalid JSON: ${err.message}`);
      }
    }
  }

  return {
    ok: errors.length === 0,
    errors,
    summary: `${enFiles.length} namespaces, ${totalKeys} keys (en <-> zh-CN)`,
  };
}

export function checkWebDictionaries(repoRoot) {
  const errors = [];
  const dictDir = path.join(repoRoot, 'apps/web/src/i18n/dictionaries');
  if (!existsSync(dictDir)) {
    return { ok: false, errors: ['Missing apps/web/src/i18n/dictionaries'], summary: '' };
  }

  let totalKeys = 0;
  let filesChecked = 0;

  // 1. Primary en.ts <-> zh-CN.ts
  const enSrc = readFileSync(path.join(dictDir, 'en.ts'), 'utf8');
  const zhSrc = readFileSync(path.join(dictDir, 'zh-CN.ts'), 'utf8');
  const enMain = parseTsObjectLiteral(enSrc, 'EN_DICTIONARY');
  const zhMain = parseTsObjectLiteral(zhSrc, 'ZH_CN_DICTIONARY');
  compareDictionaries('web/en.ts<->zh-CN.ts', enMain, zhMain, errors);
  totalKeys += enMain.size;
  filesChecked += 2;

  // 2. All sub-dictionary modules exporting *En and *Zh pairs
  const files = readdirSync(dictDir)
    .filter((f) => f.endsWith('.ts') && f !== 'en.ts' && f !== 'zh-CN.ts')
    .sort();
  for (const file of files) {
    const src = readFileSync(path.join(dictDir, file), 'utf8');
    const enMatch = src.match(/export\s+const\s+([A-Za-z0-9_]+En)\b/);
    const zhMatch = src.match(/export\s+const\s+([A-Za-z0-9_]+Zh)\b/);
    if (!enMatch || !zhMatch) {
      errors.push(`[web/${file}] expected exported *En and *Zh dictionary objects`);
      continue;
    }
    const enSub = parseTsObjectLiteral(src, enMatch[1]);
    const zhSub = parseTsObjectLiteral(src, zhMatch[1]);
    compareDictionaries(`web/${file}`, enSub, zhSub, errors);
    totalKeys += enSub.size;
    filesChecked += 1;
  }

  return {
    ok: errors.length === 0,
    errors,
    summary: `${filesChecked} dictionary files, ${totalKeys} keys (en <-> zh-CN)`,
  };
}

export function checkRustServerCatalog(repoRoot) {
  const errors = [];
  const enPath = path.join(repoRoot, 'crates/i18n/src/messages_en.rs');
  const zhPath = path.join(repoRoot, 'crates/i18n/src/messages_zh_cn.rs');
  if (!existsSync(enPath) || !existsSync(zhPath)) {
    return { ok: false, errors: ['Missing crates/i18n/src/messages_{en,zh_cn}.rs'], summary: '' };
  }
  const enMap = parseRustMessageTable(readFileSync(enPath, 'utf8'));
  const zhMap = parseRustMessageTable(readFileSync(zhPath, 'utf8'));
  if (enMap.size === 0) {
    errors.push('[crates/i18n] parsed 0 ServerMessageKey entries from messages_en.rs');
  }
  compareDictionaries('crates/i18n', enMap, zhMap, errors);
  return {
    ok: errors.length === 0,
    errors,
    summary: `${enMap.size} ServerMessageKey entries (en <-> zh-CN)`,
  };
}

function collectNonTestTsFiles(rootDir, out = []) {
  if (!existsSync(rootDir)) return out;
  const stat = statSync(rootDir);
  if (stat.isFile()) {
    out.push(rootDir);
    return out;
  }
  for (const entry of readdirSync(rootDir)) {
    const full = path.join(rootDir, entry);
    const st = statSync(full);
    if (st.isDirectory()) {
      if (entry === '__tests__' || entry === 'node_modules' || entry === 'dist') continue;
      collectNonTestTsFiles(full, out);
    } else if (
      (entry.endsWith('.ts') || entry.endsWith('.tsx'))
      && !entry.endsWith('.test.ts')
      && !entry.endsWith('.test.tsx')
      && !entry.endsWith('.spec.ts')
      && !entry.endsWith('.spec.tsx')
    ) {
      out.push(full);
    }
  }
  return out;
}

const FORBIDDEN_PATTERNS = [
  { name: 'hardcoded zh-CN comparison', re: /\blocale\s*[!=]==?\s*['"]zh-CN['"]/g },
  { name: 'hardcoded startsWith("zh") check', re: /\.startsWith\(\s*['"]zh['"]\s*\)/g },
  { name: 'hardcoded toLocaleString("en-US")', re: /\.toLocaleString\(\s*['"]en-US['"]/g },
];

export function checkNoHardcodedLocaleBranches(repoRoot) {
  const errors = [];
  const targets = [
    path.join(repoRoot, 'apps/admin-web/src'),
    path.join(repoRoot, 'apps/web/src/host'),
    path.join(repoRoot, 'apps/web/src/i18n/timeFormat.ts'),
  ];
  const files = [];
  for (const target of targets) {
    collectNonTestTsFiles(target, files);
  }
  for (const absPath of files) {
    const src = readFileSync(absPath, 'utf8');
    const relPath = path.relative(repoRoot, absPath);
    const lines = src.split('\n');
    for (let i = 0; i < lines.length; i += 1) {
      const line = lines[i];
      for (const pattern of FORBIDDEN_PATTERNS) {
        pattern.re.lastIndex = 0;
        if (pattern.re.test(line)) {
          errors.push(`${relPath}:${i + 1}: forbidden ${pattern.name}: ${line.trim()}`);
        }
      }
    }
  }
  return {
    ok: errors.length === 0,
    errors,
    summary: `${files.length} source files scanned (0 hardcoded locale branches)`,
  };
}

export function runAllI18nChecks(repoRoot = REPO_ROOT) {
  const checks = [
    ['admin-web-locales-parity', checkAdminWebLocales(repoRoot)],
    ['web-dictionaries-parity', checkWebDictionaries(repoRoot)],
    ['rust-server-catalog-parity', checkRustServerCatalog(repoRoot)],
    ['no-hardcoded-locale-branches', checkNoHardcodedLocaleBranches(repoRoot)],
  ];
  const ok = checks.every(([, result]) => result.ok);
  return { ok, checks };
}

if (process.argv[1] && path.resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  const { ok, checks } = runAllI18nChecks(REPO_ROOT);
  let passed = 0;
  for (const [name, result] of checks) {
    if (result.ok) {
      passed += 1;
      console.log(`[PASS] ${name}: ${result.summary}`);
    } else {
      console.error(`[FAIL] ${name}: ${result.errors.length} violation(s)`);
      for (const err of result.errors.slice(0, 25)) {
        console.error(`  - ${err}`);
      }
      if (result.errors.length > 25) {
        console.error(`  ... and ${result.errors.length - 25} more`);
      }
    }
  }
  if (!ok) {
    console.error(`\ni18n parity check FAILED: ${passed}/${checks.length} checks passed.`);
    process.exit(1);
  }
  console.log(`\ni18n parity check PASSED: ${passed}/${checks.length} checks passed.`);
}
