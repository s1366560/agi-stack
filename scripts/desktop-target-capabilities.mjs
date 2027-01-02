// Only a documented, target-scoped capability may differ between the six
// desktop exports. The shared capabilities remain valid on every platform.
import { LINUX_TARGETS, RESTRICTED_STDIO } from './plugin-governance/restricted-mcp.mjs';

export const DESKTOP_REQUIRED_PLATFORMS = Object.freeze([
  'macos-x86_64', 'macos-aarch64', 'windows-x86_64', 'windows-aarch64', ...LINUX_TARGETS,
]);

export function splitCapabilities(osArch, capabilities) {
  const common = capabilities.filter(value => value !== RESTRICTED_STDIO);
  const local = capabilities.filter(value => value === RESTRICTED_STDIO);
  if (local.length && !LINUX_TARGETS.includes(osArch)) {
    throw new Error('Restricted stdio capability is unavailable on ' + osArch);
  }
  return { common, local };
}

export function verifiedTargetCapabilities(doc, installerProofs = null) {
  if (doc.capabilities?.includes(RESTRICTED_STDIO)) {
    throw new Error('Restricted stdio is a platform capability, never a global capability');
  }
  const local = Object.entries(doc.platforms ?? {}).filter(([, row]) => row?.capabilities !== undefined);
  // Old manifests have no per-platform extensions.
  if (!local.length) return [];
  if (doc.profile !== 'desktop' || !(Number.parseInt(doc.max_schema_version, 10) >= 3)
    || local.length !== LINUX_TARGETS.length || local.some(([target, row]) =>
      !LINUX_TARGETS.includes(target) || !Array.isArray(row.capabilities)
        || row.capabilities.length !== 1 || row.capabilities[0] !== RESTRICTED_STDIO)) {
    throw new Error('Incomplete or unsupported target capabilities for restricted stdio');
  }
  if (installerProofs) {
    // Bind the signed claims to exactly the platform records and installers
    // verified by Client-First. An unsigned list of platform names is not proof.
    if (Object.keys(doc.platforms).length !== DESKTOP_REQUIRED_PLATFORMS.length) {
      throw new Error('Unexpected platform set in signed capability proof');
    }
    for (const target of DESKTOP_REQUIRED_PLATFORMS) {
      const row = doc.platforms[target];
      const proof = installerProofs.get(target);
      if (!proof || row?.os_arch !== target || row.host_version !== doc.host_version
        || row.max_schema_version !== doc.max_schema_version || row.host_api !== doc.host_api
        || row.manifest_file !== proof.manifest || row.installer_file !== proof.file.url
        || row.installer_sha256 !== proof.sha256 || row.installer_sha512 !== proof.file.sha512
        || row.installer_size !== proof.file.size
        || ![row.host_binary_size, row.plugin_host_binary_size].every(size => Number.isSafeInteger(size) && size > 0)
        || ![row.host_binary_sha256, row.plugin_host_binary_sha256].every(digest => /^[a-f0-9]{64}$/.test(digest))) {
        throw new Error('Invalid signed installer or host capability proof for ' + target);
      }
    }
  }
  return [RESTRICTED_STDIO];
}
