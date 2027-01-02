// Restricted guests are built inline on Linux. They never enter the legacy
// six-platform companion matrix or get a fallback to an external command.
export const LINUX_TARGETS = Object.freeze(['linux-x86_64', 'linux-aarch64']);
export const RESTRICTED_STDIO = 'host_port:restricted_stdio';
export const DESKTOP_STDIO = 'host_port:desktop_stdio:v1';

// Match PluginManifestV2::desktop_stdio_profile for source manifests.
// The packager, never the source, supplies program_variants.
function desktopMcp(manifest, packed = false) {
  const servers = manifest.runtime?.mcp_servers;
  const settings = manifest.settings?.defaults;
  const platforms = manifest.compatibility?.platforms;
  const caps = manifest.compatibility?.required_capabilities;
  if (!manifest.delivery || !Array.isArray(servers) || servers.length !== 1
      || platforms?.length !== 1 || platforms[0] !== 'desktop' || settings?.sidecar_bin !== ''
      || !Array.isArray(caps) || !caps.includes(DESKTOP_STDIO) || caps.includes(RESTRICTED_STDIO)) return false;
  const server = servers[0];
  const profile = server?.desktop_profile;
  if (profile === 'browser') {
    if (server.workspace_snapshot !== undefined
        || settings.bridge_url !== 'ws://127.0.0.1:9229/api/v1/browser-bridge/ws') return false;
  } else if (profile === 'lsp') {
    if (server.workspace_snapshot !== true || settings.language !== '' || settings.command !== '') return false;
  } else return false;
  return manifest.id === 'agistack.' + profile && server.name === 'agistack_' + profile
    && server.program === `agistack-${profile}-mcp` && server.sidecar_bin === server.program
    && server.transport === 'stdio' && server.enabled === true
    && Object.keys(server).every(key => ['name', 'program', 'sidecar_bin', 'desktop_profile',
      'enabled', 'transport', 'workspace_snapshot'].includes(key)
      || (packed && key === 'program_variants'));
}

export function restrictedMcp(manifest) {
  // Classification also runs on the signed envelope during readiness checks.
  // Only the packager can add variants. Source validation below stays strict.
  return manifest?.schema_version === '3.0' && manifest.runtime?.kind === 'mcp' && !desktopMcp(manifest, true);
}

export function restrictedMcpError(manifest) {
  const servers = manifest?.runtime?.mcp_servers;
  const caps = manifest?.compatibility?.required_capabilities;
  if ((Array.isArray(servers) && servers.some(s => s?.desktop_profile !== undefined))
      || (Array.isArray(caps) && caps.includes(DESKTOP_STDIO))) {
    return manifest.schema_version === '3.0' && manifest.runtime?.kind === 'mcp' && desktopMcp(manifest)
      ? null : 'Invalid desktop stdio profile, program, capability or launch overrides';
  }
  if (!restrictedMcp(manifest)) return null;
  if (!Array.isArray(caps) || !caps.includes(RESTRICTED_STDIO)) {
    return `v3 MCP requires ${RESTRICTED_STDIO}`;
  }
  const allowed = new Set(['name', 'transport', 'program', 'sidecar_bin', 'enabled', 'required']);
  if (!Array.isArray(servers) || !servers.length
      || servers.some(s => !s || Object.keys(s).some(key => !allowed.has(key))
        || typeof s.program !== 'string' || !/^[a-zA-Z0-9][a-zA-Z0-9_-]{0,95}$/.test(s.program)
        || s.program !== s.sidecar_bin || s.transport !== 'stdio' || (s.enabled !== undefined && s.enabled !== true) || s.required !== true)
      || new Set(servers.map(s => s.program)).size !== servers.length) {
    return 'Expected distinct signed v3 MCP stdio programs without arguments, environment or working directory';
  }
  return null;
}
