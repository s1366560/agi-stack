// Restricted guests are built inline on Linux. They never enter the legacy
// six-platform companion matrix or get a fallback to an external command.
export const LINUX_TARGETS = Object.freeze(['linux-x86_64', 'linux-aarch64']);
export const RESTRICTED_STDIO = 'host_port:restricted_stdio';

export function restrictedMcp(manifest) {
  return manifest?.schema_version === '3.0' && manifest.runtime?.kind === 'mcp';
}

export function restrictedMcpError(manifest) {
  if (!restrictedMcp(manifest)) return null;
  if (!manifest.compatibility?.required_capabilities?.includes(RESTRICTED_STDIO)) {
    return `v3 MCP requires ${RESTRICTED_STDIO}`;
  }
  const servers = manifest.runtime.mcp_servers;
  const allowed = new Set(['name', 'transport', 'program', 'sidecar_bin', 'enabled', 'required']);
  if (!Array.isArray(servers) || !servers.length
      || servers.some(s => !s || Object.keys(s).some(key => !allowed.has(key))
        || typeof s.program !== 'string' || !/^[a-zA-Z0-9][a-zA-Z0-9_-]{0,127}$/.test(s.program)
        || s.program !== s.sidecar_bin || s.transport !== 'stdio' || (s.enabled !== undefined && s.enabled !== true) || s.required !== true)
      || new Set(servers.map(s => s.program)).size !== servers.length) {
    return 'Expected distinct signed v3 MCP stdio programs without arguments, environment or working directory';
  }
  return null;
}
