// Assert the current host's physical ledger layout before testing the versions
// of individual releases, including old packages installed on a new host.
import assert from 'node:assert/strict';
import { readFileSync } from 'node:fs';

const owners = new Map([
  ['agistack.agent-runtime', 'agistack.agent-runtime'],
  ['agistack.bot-agent-bridge', 'agistack.agent-runtime'],
  ['agistack.deliverables', 'agistack.agent-runtime'],
  ['agistack.plan-todo', 'agistack.plan-todo'],
  ['agistack.subagent-team', 'agistack.plan-todo'],
  ['agistack.orchestration', 'agistack.orchestration'],
  ['agistack.workflows', 'agistack.orchestration'],
]);

export function installedVersions(path) {
  const { packages, parallel = {} } = JSON.parse(readFileSync(path, 'utf8'));
  const records = Object.create(null);
  for (const [root, entry] of Object.entries(packages)) {
    if (!owners.has(root)) {
      assert.equal(entry.components, undefined);
      if (Object.hasOwn(entry, 'plugin_id')) assert.equal(entry.plugin_id, root);
      records[root] = entry;
      continue;
    }
    assert.equal(owners.get(root), root);
    assert.deepEqual(Object.keys(entry), ['components']);
    assert.ok(Object.keys(entry.components).length > 0);
    for (const [id, record] of Object.entries(entry.components)) {
      assert.equal(owners.get(id), root);
      assert.equal(record.plugin_id, id);
      assert.equal(parallel[id], undefined);
      assert.equal(records[id], undefined);
      records[id] = record;
    }
  }
  return records;
}
