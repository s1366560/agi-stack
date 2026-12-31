import assert from 'node:assert/strict';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import test from 'node:test';
import { installedLedger, installedVersions } from '../tests/e2e/lib/installed_versions.mjs';

const root = 'agistack.automations';
const scheduler = 'agistack.orchestration';
const flows = 'agistack.workflows';
const extra = 'agistack.workflows.extra';
const version = (plugin_id, version = '1.0.0') => ({ plugin_id, version });
const group = components => ({ components });

function save(t) {
  const dir = mkdtempSync(join(tmpdir(), 'plugin-versions-'));
  t.after(() => rmSync(dir, { recursive: true, force: true }));
  const path = join(dir, 'installed-versions.json');
  return (packages, parallel = {}) => {
    writeFileSync(path, JSON.stringify({ packages, parallel }));
    return path;
  };
}

test('automation adoption compares exact independent records without manufacturing an installed parent', t => {
  const write = save(t);
  const release = { installation: 'existing', revision: 2 };
  const child = { ...version(scheduler), parallel: release };
  const previous = installedLedger(write({ [root]: group({ [scheduler]: child }) }));
  assert.deepEqual(Object.keys(previous.packages), [scheduler]);
  assert.deepEqual(previous.packages[scheduler], version(scheduler));
  const current = installedLedger(write({
    [root]: group({
      [root]: version(root),
      [scheduler]: {
        ...version(scheduler, '2.0.0'),
        parallel: { ...release, revision: 3, previous: version(scheduler) },
      },
      [flows]: version(flows),
    }),
    [extra]: version(extra),
  }, { [extra]: { installation: 'unrelated' } }));
  assert.deepEqual(current.parallel[scheduler].previous, previous.packages[scheduler]);
  assert.equal(current.parallel[scheduler].installation, previous.parallel[scheduler].installation);
  assert.equal(current.parallel[extra].installation, 'unrelated');
  assert.equal(current.packages[flows].plugin_id, flows);
  assert.equal(current.packages[extra].plugin_id, extra);
});

test('ledger checks reject aliases, mixed layouts, wrong history and duplicate ownership', t => {
  const write = save(t);
  const components = { [flows]: version(flows) };
  const correct = { [root]: group(components) };
  for (const packages of [
    { [scheduler]: group(components) },
    { [root]: group({ [extra]: version(extra) }) },
    { [root]: group({ [flows]: version(scheduler) }) },
    { [root]: group({ [flows]: { ...version(flows), parallel: { previous: version(root) } } }) },
    { [extra]: group(components) },
    { [root]: group({}) },
    { ...correct, [flows]: version(flows) },
    { ...correct, [scheduler]: group(components) },
  ]) {
    assert.throws(() => installedVersions(write(packages)), assert.AssertionError);
  }
  assert.throws(() => installedLedger(write(correct, { [flows]: {} })), assert.AssertionError);
  assert.throws(() => installedLedger(write(correct, { [extra]: {} })), assert.AssertionError);
});
