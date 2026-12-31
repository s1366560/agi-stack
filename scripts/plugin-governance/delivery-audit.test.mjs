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

test('v3 process ports require explicit matching signed capability declarations', () => {
  for (const port of ['sandbox_duplex', 'sandbox']) {
    const m = manifest();
    m.permissions.required.push('event:request:host.' + port);
    assert.equal(auditPluginContractChange({ manifest: m }).code, 'BLOCK_INVALID_DELIVERY');
    m.permissions.required.push(port === 'sandbox' ? 'sandbox:provider:bind' : 'sandbox:duplex', 'secret:self');
    assert.equal(auditPluginContractChange({ manifest: m }).code, 'BLOCK_UNDECLARED_RUNTIME_FEATURE');
    m.compatibility.required_capabilities.push('host_port:' + port + ':v1');
    const accepted = auditPluginContractChange({ manifest: m });
    assert.equal(accepted.blocked, false, accepted.message);
    assert.equal(accepted.requiresClientFirst, true);
  }
});

test('process permission pairs are exact and resource ports also support in-process v3 Wasm', () => {
  const sample = manifest();
  const port = 'event:request:host.sandbox';
  const capability = 'host_port:sandbox:v1';
  sample.compatibility.required_capabilities.push(capability);
  sample.permissions.required.push(port, 'sandbox:provider:bind', 'secret:self');
  const code = m => auditPluginContractChange({ manifest: m }).code;
  for (const mutate of [
    m => { m.permissions.required.push('process:acp'); },
    m => { m.permissions.optional = ['sandbox:duplex']; },
    m => { m.permissions.required = ['secret:self']; delete m.delivery.delegations; },
    m => { m.permissions.optional = [port]; },
    m => { m.schema_version = '2.2'; delete m.delivery; },
    m => { m.runtime.kind = 'declarative'; delete m.delivery.delegations; },
  ]) {
    const copy = structuredClone(sample);
    mutate(copy);
    assert.equal(code(copy), 'BLOCK_INVALID_DELIVERY');
  }
  delete sample.delivery.delegations;
  delete sample.runtime.execution;
  delete sample.runtime.activation;
  assert.equal(code(sample), null);
  assert.ok(auditPluginContractChange({ manifest: sample }).requiredCapabilities.includes(capability));
});
