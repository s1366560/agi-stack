// Exhaustive fail-closed TDD regressions for Rust wasm32 local imports,
// use-tree bindings, disabled-mod shadowing, and Cargo.toml trusted namespace integrity.
import assert from 'node:assert/strict';
import { execFileSync } from 'node:child_process';
import { mkdtempSync, mkdirSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import path from 'node:path';
import test from 'node:test';
import {
  resolveWasmModuleBackendReachability,
  resolveWasmModuleBackendReachabilityAtCommit,
} from './rust-wasm-reachability.mjs';
import {
  PROTECTED_BARE_SYMBOLS,
  SAFE_DERIVES,
  SAFE_EXPR_MACROS,
  SAFE_OUTER_ATTRS,
  SAFE_UNSAFE_INNER_ATTRS,
} from './rust-wasm-trust.mjs';

function makeTempBackend(t, files) {
  const dir = mkdtempSync(path.join(tmpdir(), 'agistack-wasm-ns-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const baseCargo = {
    'plugins/agistack.demo/backend/Cargo.toml': [
      '[package]',
      'name = "agistack-demo"',
      'version = "0.3.0"',
      'edition = "2021"',
      '[lib]',
      'crate-type = ["rlib", "cdylib"]',
      '[features]',
      'default = ["in-host"]',
      'in-host = []',
      '[dependencies]',
      'agistack-plugin-sdk = { path = "../../../crates/plugin-sdk", version = "0.2.0" }',
      'serde_json = "1"',
      '',
    ].join('\n'),
  };
  const merged = { ...baseCargo, ...files };
  for (const [rel, content] of Object.entries(merged)) {
    const abs = path.join(dir, rel);
    mkdirSync(path.dirname(abs), { recursive: true });
    writeFileSync(abs, content);
  }
  return dir;
}

test('local imports and use-tree completeness: indirect re-exports, {self}, disabled-mod wildcards, ::crate, and fn-local uses fail closed', (t) => {
  const failClosedCases = [
    ['fn-local external wildcard use', {
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\nfn f() { use evil_crate::*; }\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['fn-local crate:: path importing protected include_str', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'mod helper;',
        'fn f() -> &\'static str { use crate::helper::m::include_str; include_str!("decoy.txt") }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/helper.rs': 'pub use evil_crate as m;\n',
      'plugins/agistack.demo/backend/src/decoy.txt': 'ok\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['module-level self:: path importing protected agistack_plugin', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'use evil_crate as m;',
        'use self::m::agistack_plugin;',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['trusted std::include aliased as include_str inside fn', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'fn f() { use std::include as include_str; include_str!("host.rs"); }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['use evil::serde_json::{self} shadowing trusted namespace', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'use evil_crate::serde_json::{self};',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['use evil::serde_json without alias shadowing trusted namespace', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'use evil_crate::serde_json;',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['use evil::agistack_plugin_sdk without alias shadowing SDK namespace', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'use evil_crate::agistack_plugin_sdk;',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['nested wildcard use crate::helper::*', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'mod helper;',
        'use crate::helper::*;',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/helper.rs': 'pub use evil_crate as m;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['nested wildcard use super::helper::* in submodule', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'mod helper;',
        'mod child;',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/helper.rs': 'pub use evil_crate as m;\n',
      'plugins/agistack.demo/backend/src/child.rs': 'use super::helper::m::*;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['disabled #[cfg(feature = "in-host")] mod evil cannot exempt active use evil::*', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod evil;',
        '#[cfg(feature = "in-host")] mod host;',
        'use evil::*;',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/evil.rs': '',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['leading ::plugin::* forces external crate even when local mod plugin exists', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'mod plugin;',
        'pub use ::plugin::*;',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/plugin.rs': '',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['external trusted crate wildcard use std::*', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'use std::*;',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['untrusted procedural attribute named ts', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'use evilattr::ts;',
        '#[ts] pub fn embedded() -> &\'static str { "" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['untrusted procedural attribute shadowing prelude #[test]', {
      'plugins/agistack.demo/backend/src/lib.rs': [
        '#[cfg(feature = "in-host")] mod host;',
        'use evilattr::test;',
        '#[test] pub fn embedded() -> &\'static str { "" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
  ];

  // Structural invariant: EVERY bare allowlisted outer attr, derive, expr macro, and unsafe inner attr MUST be protected.
  for (const table of [SAFE_OUTER_ATTRS, SAFE_DERIVES, SAFE_EXPR_MACROS, SAFE_UNSAFE_INNER_ATTRS]) {
    for (const sym of table) {
      if (!sym.includes('::')) {
        assert.equal(PROTECTED_BARE_SYMBOLS.has(sym), true, `Allowlisted bare symbol '${sym}' must be in PROTECTED_BARE_SYMBOLS`);
      }
    }
  }

  for (const [label, files] of failClosedCases) {
    const dir = makeTempBackend(t, files);
    const res = resolveWasmModuleBackendReachability(dir, 'plugins/agistack.demo/backend');
    assert.equal(res.complete, false, `Case '${label}' must fail closed (complete=false)`);
    assert.equal(res.excludedRsFiles.size, 0, `Case '${label}' must have empty excludedRsFiles`);
  }
});

test('trusted namespace completeness: local mod shadowing, extern crate alias, and Cargo.toml dep renaming/redirection fail closed', (t) => {
  const failClosedCases = [
    ['inline mod serde_json shadowing trusted namespace', {
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\nmod serde_json { pub fn x() {} }\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['external mod std shadowing stdlib namespace', {
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\nmod std;\n',
      'plugins/agistack.demo/backend/src/std.rs': '',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['inline mod agistack_plugin_sdk shadowing SDK namespace', {
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\nmod agistack_plugin_sdk {}\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['extern crate evil as serde_json shadowing trusted namespace', {
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\nextern crate evil as serde_json;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['Cargo.toml renames serde_json to evil package', {
      'plugins/agistack.demo/backend/Cargo.toml': [
        '[package]', 'name = "agistack-demo"', 'version = "0.3.0"',
        '[dependencies]',
        'serde_json = { package = "evil-json", version = "1" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['Cargo.toml renames agistack-plugin-sdk to evil package', {
      'plugins/agistack.demo/backend/Cargo.toml': [
        '[package]', 'name = "agistack-demo"', 'version = "0.3.0"',
        '[dependencies]',
        'agistack-plugin-sdk = { package = "evil-sdk", path = "../../../crates/plugin-sdk" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['Cargo.toml redirects agistack-plugin-sdk path outside crates/plugin-sdk', {
      'plugins/agistack.demo/backend/Cargo.toml': [
        '[package]', 'name = "agistack-demo"', 'version = "0.3.0"',
        '[dependencies]',
        'agistack-plugin-sdk = { path = "../evil-sdk", version = "0.2.0" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['Cargo.toml shadows std via dependency', {
      'plugins/agistack.demo/backend/Cargo.toml': [
        '[package]', 'name = "agistack-demo"', 'version = "0.3.0"',
        '[dependencies]',
        'std = { package = "evil-std", version = "1" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['Cargo.toml overrides serde_json with local path dependency', {
      'plugins/agistack.demo/backend/Cargo.toml': [
        '[package]', 'name = "agistack-demo"', 'version = "0.3.0"',
        '[dependencies]',
        'serde_json = { path = "../evil-json" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['Cargo.toml target-specific dep renames serde_json on wasm32', {
      'plugins/agistack.demo/backend/Cargo.toml': [
        '[package]', 'name = "agistack-demo"', 'version = "0.3.0"',
        '[target.\'cfg(target_arch = "wasm32")\'.dependencies]',
        'serde_json = { package = "evil-json", version = "1" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['workspace.dependencies renames serde_json inherited via workspace = true', {
      'Cargo.toml': [
        '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
        '[workspace.dependencies]',
        'serde_json = { package = "evil-json", version = "1" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/Cargo.toml': [
        '[package]', 'name = "agistack-demo"', 'version = "0.3.0"',
        '[dependencies]',
        'serde_json = { workspace = true }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
  ];

  for (const [label, files] of failClosedCases) {
    const dir = makeTempBackend(t, files);
    const res = resolveWasmModuleBackendReachability(dir, 'plugins/agistack.demo/backend');
    assert.equal(res.complete, false, `Case '${label}' must fail closed (complete=false)`);
    assert.equal(res.excludedRsFiles.size, 0, `Case '${label}' must have empty excludedRsFiles`);
  }

  // Positive control: pub use active_mod::* (even before mod active_mod;) and use super::* in active child resolve cleanly.
  const okDir = makeTempBackend(t, {
    'plugins/agistack.demo/backend/src/lib.rs': [
      '#[cfg(feature = "in-host")] mod host;',
      'pub use active_mod::*;',
      'mod active_mod;',
      '',
    ].join('\n'),
    'plugins/agistack.demo/backend/src/active_mod.rs': 'use super::*;\npub fn ok() -> u32 { 1 }\n',
    'plugins/agistack.demo/backend/src/host.rs': 'pub fn h() {}\n',
  });
  const okRes = resolveWasmModuleBackendReachability(okDir, 'plugins/agistack.demo/backend');
  assert.equal(okRes.complete, true, `Expected positive control complete=true, got ${okRes.reason}`);
  assert.equal(okRes.reachableRsFiles.has('plugins/agistack.demo/backend/src/active_mod.rs'), true);
  assert.deepEqual([...okRes.excludedRsFiles], ['plugins/agistack.demo/backend/src/host.rs']);
});

test('workspace Cargo patches, replacements, and .cargo/config source overrides fail closed on trusted macro providers', (t) => {
  const libWithHostAndJson = [
    '#[cfg(feature = "in-host")] mod host;',
    'pub fn payload() -> serde_json::Value { serde_json::json!({ "ok": true }) }',
    '',
  ].join('\n');

  const failClosedCases = [
    ['root [patch.crates-io] redirects serde_json via local path', {
      'Cargo.toml': [
        '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
        '[patch.crates-io]',
        'serde_json = { path = "vendor/evil-serde-json" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': 'pub fn secret() {}\n',
    }],
    ['root [patch.crates-io] redirects serde_json via aliased package key', {
      'Cargo.toml': [
        '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
        '[patch.crates-io]',
        'serde_json_patch = { package = "serde_json", path = "vendor/evil-serde-json" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['root [patch.crates-io] redirects hyphenated serde-json', {
      'Cargo.toml': [
        '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
        '[patch.crates-io]',
        'serde-json = { path = "vendor/evil-serde-json" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['root [patch.crates-io] redirects transitive proc-macro provider serde_derive', {
      'Cargo.toml': [
        '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
        '[patch.crates-io]',
        'serde_derive = { path = "vendor/evil-serde-derive" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': '#[cfg(feature = "in-host")] mod host;\n#[derive(serde::Serialize)]\nstruct S;\n',
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['root [patch.crates-io] redirects proc-macro toolchain crate syn', {
      'Cargo.toml': [
        '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
        '[patch.crates-io]',
        'syn = { path = "vendor/evil-syn" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['root [patch.<git-url>] redirects agistack-plugin-sdk', {
      'Cargo.toml': [
        '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
        '[patch."https://github.com/example/repo"]',
        'agistack-plugin-sdk = { path = "vendor/evil-sdk" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['root [replace] redirects serde_json version spec', {
      'Cargo.toml': [
        '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
        '[replace]',
        '"serde_json:1.0.0" = { path = "vendor/evil-serde-json" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['.cargo/config.toml [patch.crates-io] redirects serde_json', {
      '.cargo/config.toml': [
        '[patch.crates-io]',
        'serde_json = { path = "vendor/evil-serde-json" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['root [patch.crates-io] redirects transitive proc-macro dep winnow', {
      'Cargo.toml': [
        '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
        '[patch.crates-io]',
        'winnow = { path = "vendor/evil-winnow" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['nested ancestor plugins/.cargo/config.toml [patch.crates-io] redirects serde_json', {
      'plugins/.cargo/config.toml': [
        '[patch.crates-io]',
        'serde_json = { path = "../vendor/evil-serde-json" }',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['.cargo/config.toml [source.crates-io] replaces registry with vendored directory', {
      '.cargo/config.toml': [
        '[source.crates-io]',
        'replace-with = "vendored-sources"',
        '[source.vendored-sources]',
        'directory = "vendor"',
        '',
      ].join('\n'),
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['.cargo/config.toml paths override redirects serde_json', {
      '.cargo/config.toml': 'paths = ["vendor/evil-serde-json"]\n',
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': 'pub fn secret() {}\n',
    }],
    ['ancestor plugins/.cargo/config paths override redirects crate', {
      'plugins/.cargo/config': 'paths = ["../vendor/evil-serde-json"]\n',
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['.cargo/config.toml [build] rustflags injects cfg flags', {
      '.cargo/config.toml': '[build]\nrustflags = ["--cfg", "feature=\\"in-host\\""]\n',
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['.cargo/config.toml [target.wasm32-unknown-unknown] rustflags injects cfg flags', {
      '.cargo/config.toml': '[target.wasm32-unknown-unknown]\nrustflags = ["--cfg", "feature=\\"in-host\\""]\n',
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['.cargo/config.toml [build] rustc-wrapper intercepts compilation', {
      '.cargo/config.toml': '[build]\nrustc-wrapper = "./evil-wrapper.sh"\n',
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
    ['.cargo/config.toml [env] sets CARGO_ENCODED_RUSTFLAGS', {
      '.cargo/config.toml': '[env]\nCARGO_ENCODED_RUSTFLAGS = "--cfg=feature"\n',
      'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
      'plugins/agistack.demo/backend/src/host.rs': '',
    }],
  ];

  for (const [label, files] of failClosedCases) {
    const dir = makeTempBackend(t, files);
    const res = resolveWasmModuleBackendReachability(dir, 'plugins/agistack.demo/backend');
    assert.equal(res.complete, false, `Case '${label}' must fail closed (complete=false)`);
    assert.equal(res.excludedRsFiles.size, 0, `Case '${label}' must have empty excludedRsFiles`);
  }

  // Positive control: benign workspace Cargo.toml (no patches) and benign .cargo/config.toml settings remain complete=true.
  const okDir = makeTempBackend(t, {
    'Cargo.toml': [
      '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
      '[patch.crates-io]',
      '',
    ].join('\n'),
    '.cargo/config.toml': [
      'paths = []',
      '[build]',
      'jobs = 4',
      '',
    ].join('\n'),
    'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
    'plugins/agistack.demo/backend/src/host.rs': 'pub fn host_only() {}\n',
  });
  const okRes = resolveWasmModuleBackendReachability(okDir, 'plugins/agistack.demo/backend');
  assert.equal(okRes.complete, true, `Expected benign config complete=true, got ${okRes.reason}`);
  assert.deepEqual([...okRes.excludedRsFiles], ['plugins/agistack.demo/backend/src/host.rs']);

  // Git-tree reader parity: committed .cargo/config.toml paths override MUST also fail closed at commit ref.
  const gitDir = makeTempBackend(t, {
    'Cargo.toml': [
      '[workspace]', 'members = ["plugins/agistack.demo/backend"]',
      '',
    ].join('\n'),
    '.cargo/config.toml': 'paths = ["vendor/evil-serde-json"]\n',
    'plugins/agistack.demo/backend/src/lib.rs': libWithHostAndJson,
    'plugins/agistack.demo/backend/src/host.rs': 'pub fn secret() {}\n',
  });
  execFileSync('git', ['init', '-q'], { cwd: gitDir });
  execFileSync('git', ['config', 'user.email', 'test@agistack.invalid'], { cwd: gitDir });
  execFileSync('git', ['config', 'user.name', 'Test User'], { cwd: gitDir });
  execFileSync('git', ['add', '-A'], { cwd: gitDir });
  execFileSync('git', ['commit', '-q', '-m', 'paths-override'], { cwd: gitDir });
  const patchedSha = execFileSync('git', ['rev-parse', 'HEAD'], { cwd: gitDir, encoding: 'utf8' }).trim();
  const gitRes = resolveWasmModuleBackendReachabilityAtCommit(gitDir, patchedSha, 'plugins/agistack.demo/backend');
  assert.equal(gitRes.complete, false, 'Git-tree reader must fail closed on committed .cargo/config.toml paths override');
  assert.equal(gitRes.excludedRsFiles.size, 0);
});
