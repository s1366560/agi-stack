// Resolve dependencies against the versions that will actually ship. The same
// rules apply before and after the release transaction, including client deferral.
import { trySatisfiesRange, validateSemverRange } from './semver.mjs';

export function indexProviders(inventory) {
  const ids = new Map();
  for (const plugin of inventory.allPlugins) {
    const keys = [
      plugin.id,
      ...(plugin.manifest?.provides ?? []),
      ...(plugin.manifest?.events?.handles ?? []).map(({ topic }) => `event:${topic}`),
    ];
    for (const key of keys) {
      if (!ids.has(key)) ids.set(key, new Set());
      ids.get(key).add(plugin.id);
    }
  }
  return { ids, plugins: inventory.byId };
}

export function compatibleProviders(providers, dep, getVersion, consumerId, retained = new Set(), baseline = null) {
  const required = providers.plugins.get(consumerId)?.manifest?.delivery?.requires?.[dep.target];
  return [...(providers.ids.get(dep.target) ?? [])].filter((id) => {
    const version = getVersion(id);
    const archived = baseline?.packages?.[id];
    const delivery = retained.has(id)
      ? (archived?.release_tag === `${id}@${version}` ? archived.delivery : null)
      : providers.plugins.get(id)?.manifest?.delivery;
    return id !== consumerId && version
      && (required === undefined || delivery?.provides?.[dep.target] === required)
      && (!dep.version_range || trySatisfiesRange(version, dep.version_range).matched);
  });
}

export function checkReleaseDependencies(inventory, versions, deferredIds, baseline = null) {
  const providers = indexProviders(inventory);
  const issues = [];
  for (const plugin of inventory.officialPlugins) {
    if (deferredIds.has(plugin.id)) continue;
    for (const dep of plugin.dependencies) {
      if (dep.version_range) {
        try {
          validateSemverRange(dep.version_range);
        } catch (error) {
          issues.push({
            code: 'BLOCK_INVALID_SEMVER_RANGE',
            plugin_id: plugin.id,
            message: `${plugin.id} declares invalid dependency range '${dep.version_range}' for ${dep.target}: ${error.message}`,
          });
          continue;
        }
      }
      if (dep.optional || compatibleProviders(providers, dep, (id) => versions.get(id), plugin.id, deferredIds, baseline).length) continue;
      const candidates = [...(providers.ids.get(dep.target) ?? [])].map((id) => `${id}@${versions.get(id) ?? 'unreleased'}`);
      issues.push({
        code: candidates.length ? 'BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE' : 'BLOCK_MISSING_DEPENDENCY',
        plugin_id: plugin.id,
        message: `${plugin.id} requires ${dep.target} ${dep.version_range ?? ''}, incompatible with ${candidates.join(', ') || 'missing provider'}`,
      });
    }
  }
  return issues;
}
