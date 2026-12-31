// Keep these exact grant pairs aligned with plugin-abi/manifest/resource_ports.rs.
// An ordinary in-process Wasm guest can use resource ports too.
const DUPLEX = 'event:request:host.sandbox_duplex';
const SANDBOX = 'event:request:host.sandbox';
const ports = new Map([
  [DUPLEX, { capability: 'host_port:sandbox_duplex:v1', grant: 'sandbox:duplex' }],
  [SANDBOX, { capability: 'host_port:sandbox:v1', grant: 'sandbox:provider:bind' }],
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
  for (const [port, spec] of ports) {
    if (optional.has(port)) return port + ' must be a required grant';
    if (!required.has(port)) continue;
    if (manifest.schema_version !== '3.0' || manifest.runtime?.kind !== 'wasm_module'
      || manifest.runtime.parallel !== true || !required.has(spec.grant)) {
      return port + ' requires a parallel v3 Wasm guest and ' + spec.grant;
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
