// Keep these exact grant pairs aligned with plugin-abi/manifest/resource_ports.rs.
// An ordinary in-process Wasm guest can use resource ports too.
const DUPLEX = 'event:request:host.sandbox_duplex';
const SANDBOX = 'event:request:host.sandbox';
const ports = new Map([
  [DUPLEX, { capability: 'host_port:sandbox_duplex:v1', grants: ['sandbox:duplex', 'secret:self', 'process:acp'] }],
  [SANDBOX, { capability: 'host_port:sandbox:v1', grants: ['sandbox:provider:bind', 'storage:kv:self', 'secret:self'] }],
  ['event:request:host.device_transport', { capability: 'host_port:device_transport:v1', grants: ['device:transport', 'storage:kv:self', 'storage:journal:self', 'secret:self'] }],
  ['event:request:host.tool_access', { capability: 'host_port:tool_access:v1', grants: ['storage:journal:self', 'event:handle:bot.worker.tick.v1'] }],
  ['event:request:host.journal_worker', { capability: 'host_port:journal_worker:v1', grants: ['storage:journal:self', 'storage:kv:self', 'event:request:bot.worker.tick.v1', 'event:handle:bot.worker.tick.v1'] }],
  ['event:request:host.eval_transport', { capability: 'host_port:eval_transport:v1', grants: ['evals:transport', 'secret:self'] }],
  ['event:request:host.mcp_connections', { capability: 'host_port:mcp_connections:v1', grants: ['mcp:connections', 'secret:self'] }],
  ['event:request:host.harness', { capability: 'host_port:harness:v1', grants: ['llm:use', 'storage:journal:self'] }],
  ['event:request:host.model_provider', { capability: 'host_port:model_provider:v1', grants: ['llm:bind', 'llm:use', 'storage:kv:self', 'secret:self'] }],
  ['event:request:host.desktop_control', { capability: 'host_port:desktop_control:v1', grants: ['desktop:control'] }],
  ['event:request:host.desktop_assistant', { capability: 'host_port:desktop_assistant:v1', grants: ['desktop:surface', 'desktop:consent', 'desktop:input', 'desktop:inspect', 'desktop:audio', 'desktop:browser_isolated', 'storage:kv:self', 'storage:journal:self'] }],
  ['event:request:host.mounts', { capability: 'host_port:mounts:v1', grants: ['workspace:mounts', 'storage:kv:self'] }],
  ['event:request:host.tool_runtime', { capability: 'host_port:tool_runtime:v1', grants: ['sandbox:exec', 'network:public_https'] }],
]);
const processGrants = new Map([
  ['process:acp', [DUPLEX]], ['sandbox:duplex', [DUPLEX]],
  ['sandbox:provider:bind', [SANDBOX]], ['secret:self', [DUPLEX, SANDBOX]],
]);

export function resourceCapabilities(manifest) {
  const required = new Set(manifest.permissions?.required ?? []);
  return [...ports].filter(([port]) => required.has(port)).map(([, spec]) => spec.capability);
}

export function resourcePortError(manifest) {
  const required = new Set(manifest.permissions?.required ?? []);
  const optional = new Set(manifest.permissions?.optional ?? []);
  if (manifest.schema_version === '3.0' && manifest.runtime?.kind === 'wasm_module') {
    for (const route of manifest.routes ?? []) {
      if (route.method !== 'WS') continue;
      const mounted = (manifest.id === 'agistack.dev-workspace' && route.path === '/terminals/{id}'
              && required.has('event:request:host.mounts'))
          || (manifest.id === 'agistack.cloud-edge' && route.path === '/device-tunnel'
              && required.has('event:request:host.device_transport'));
      if (!mounted) return 'unbound WebSocket resource ' + route.path;
    }
  }
  for (const [port, spec] of ports) {
    if (optional.has(port)) return port + ' must be a required grant';
    if (!required.has(port)) continue;
    if (manifest.runtime?.execution === 'process' && port !== SANDBOX && port !== DUPLEX) {
      return port + ' requires an in-process Wasm guest';
    }
    if (manifest.schema_version !== '3.0' || manifest.runtime?.kind !== 'wasm_module'
      || manifest.runtime.parallel !== true || !spec.grants.every(grant => required.has(grant))) {
      return port + ' requires a parallel v3 Wasm guest and ' + spec.grants.join(', ');
    }
  }
  if (manifest.runtime?.execution === 'process' && manifest.runtime.activation === 'on_request') {
    for (const [grant, allowed] of processGrants) {
      if ((required.has(grant) || optional.has(grant)) && !allowed.some(port => required.has(port))) {
        return grant + ' needs the matching v3 process port';
      }
    }
  }
  return null;
}
