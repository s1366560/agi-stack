import assert from 'node:assert/strict';
import {readFileSync, readdirSync} from 'node:fs';
import {join, resolve} from 'node:path';
import test from 'node:test';
import {resourceCapabilities, resourcePortError} from './resource-ports.mjs';
import {parseToml} from './toml.mjs';

const root = resolve(import.meta.dirname, '../../plugins');

// Service contracts remain valid for historical archives, never for new
// first-party releases. Exercise real TOML, including optional permissions.
test('all current releases are parallel and have no legacy service dependency', () => {
  const ids = readdirSync(root).filter(name => name.startsWith('agistack.'));
  assert.ok(ids.length);
  for (const id of ids) {
    const m = parseToml(readFileSync(join(root,id,'agistack-plugin.toml'), 'utf8'));
    assert.equal(m.id, id);
    assert.equal(m.runtime.parallel, true, id);
    const permissions = [...m.permissions?.required ?? [], ...m.permissions?.optional ?? []];
    assert.deepEqual(permissions.filter(p => p.startsWith('event:request:host.service.')), [], id);
    assert.deepEqual(Object.keys(m.compatibility?.service_contracts ?? {}), [], id);
    assert.equal(resourcePortError(m), null, id);
    for (const cap of resourceCapabilities(m)) {
      assert.ok(m.compatibility.required_capabilities.includes(cap), id + ' needs ' + cap);
    }
  }
});
