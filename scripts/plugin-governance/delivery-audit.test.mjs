import assert from 'node:assert/strict';
import test from 'node:test';
import { auditPluginContractChange } from './contract-audit.mjs';

const handler = 'example.run';
const topic = 'provider.execute';
function manifest() {
  return {
    id: 'example.bridge', version: '1.0.0', schema_version: '3.0',
    delivery: {
      abi_major: 3, data_read_min: 1, data_read_max: 1, data_write: 1,
      delegations: { [handler]: { source: 'example.source', provider: 'example.provider', permission: 'write', topic } },
    },
    compatibility: { host_api: '^0.2.0', required_capabilities: ['execution:process:v2', 'wasm_abi:journal:v1'] },
    dependencies: [{ target: 'example.provider' }], events: { handles: [{ topic: handler }] },
    runtime: { kind: 'wasm_module', parallel: true, execution: 'process', activation: 'on_request' },
    permissions: { required: ['storage:journal:self', 'event:request:' + topic] },
  };
}

test('release planning checks v3 delegation bindings before assigning versions', () => {
  const code = manifest => auditPluginContractChange({ manifest }).code;
  assert.notEqual(code(manifest()), 'BLOCK_INVALID_DELIVERY');
  for (const mutate of [
    m => { m.runtime.execution = undefined; },
    m => { m.events.handles = []; },
    m => { m.dependencies = []; },
    m => { m.permissions.required.shift(); },
    m => { m.permissions.required.pop(); },
    m => { m.delivery.delegations[handler].source = m.id; },
    m => { m.delivery.delegations[handler].provider = 'host'; },
    m => { m.delivery.delegations[handler].permission = '*'; },
    m => { m.delivery.delegations[handler].topic = 'host.task'; m.permissions.required.push('event:request:host.task'); },
    m => { m.ui = { native_companion: {} }; },
  ]) {
    const sample = manifest();
    mutate(sample);
    assert.equal(code(sample), 'BLOCK_INVALID_DELIVERY', String(mutate));
  }
});
