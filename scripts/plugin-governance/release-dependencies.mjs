// Resolve dependencies against the versions that will actually ship. The same
// rules apply before and after the release transaction, including client deferral.
import { trySatisfiesRange, validateSemverRange } from './semver.mjs';

export function indexProviders(inventory, getVersion, retained, baseline) {
  const ids = new Map();
  const plugins = new Map(inventory.byId);
  for (const [id, candidate] of inventory.byId) {
    const version = getVersion(id);
    const archived = baseline?.packages?.[id];
    const snapshot = archived?.dependency_metadata?.[version];
    if (retained.has(id)) {
      // Pre-migration catalogs lack dependency metadata. Keep their
      // SemVer constraints, but never borrow a candidate's protocol.
      const delivery = archived?.release_tag === `${id}@${version}` ? archived.delivery : null;
      plugins.set(id, { ...candidate,
        dependencies: snapshot?.dependencies ?? candidate.dependencies,
        manifest: snapshot ?? { ...candidate.manifest, delivery },
      });
    }
    const plugin = plugins.get(id);
    const keys = [
      id,
      ...(plugin.manifest?.provides ?? []),
      ...(plugin.manifest?.events?.handles ?? []).map(({ topic }) => `event:${topic}`),
    ];
    for (const key of keys) {
      if (!ids.has(key)) ids.set(key, new Set());
      ids.get(key).add(id);
    }
  }
  return { ids, plugins };
}

export function compatibleProviders(providers, dep, getVersion, consumerId) {
  const required = providers.plugins.get(consumerId)?.manifest?.delivery?.requires?.[dep.target];
  return [...(providers.ids.get(dep.target) ?? [])].filter((id) => {
    const version = getVersion(id);
    const delivery = providers.plugins.get(id)?.manifest?.delivery;
    return id !== consumerId && version
      && (required === undefined || delivery?.provides?.[dep.target] === required)
      && (!dep.version_range || trySatisfiesRange(version, dep.version_range).matched);
  });
}

export function checkReleaseDependencies(inventory, versions, deferredIds, baseline = null) {
  const version = id => versions.get(id);
  const providers = indexProviders(inventory, version, deferredIds, baseline);
  const issues = [];
  for (const { id } of inventory.officialPlugins) {
    const plugin = providers.plugins.get(id);
    if (deferredIds.has(id) && !version(id)) continue;
    for (const dep of plugin.dependencies) {
      // Legacy catalogs cannot describe unrelated pending edges. Only use
      // the checkout as a fallback for constraints on a selected provider.
      if (deferredIds.has(id) && !baseline?.packages?.[id]?.dependency_metadata?.[version(id)]) {
        const candidates = providers.ids.get(dep.target) ?? [];
        if (![...candidates].some(provider => !deferredIds.has(provider))) continue;
      }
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
      if (dep.optional || compatibleProviders(providers, dep, version, plugin.id).length) continue;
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
