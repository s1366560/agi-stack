// Resolve dependencies against the versions that will actually ship. The same
// rules apply before and after the release transaction, including client deferral.
import { join } from 'node:path';
import { AUTOMATIONS, checkAutomationRelease } from './automation-bundle.mjs';
import { hiddenRelease, indexMarketPolicy, readMarketPolicy } from './market-policy.mjs';
import { isPrerelease, maxSemver, trySatisfiesRange, validateSemverRange } from './semver.mjs';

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

// A receipt reserves a version forever. It is a usable provider only while
// visible in the signed catalog and in the prospective distribution policy.
export function availableVersion(pkg, id, preferred, policy) {
  if (!preferred) return null;
  const versions = [...(pkg?.exported_versions ?? [preferred]), ...Object.keys(pkg?.version_digests ?? {})];
  const visible = versions.filter(v => !hiddenRelease(policy, id, v));
  if (visible.includes(preferred)) return preferred;
  const stable = maxSemver(visible.filter(v => !isPrerelease(v)));
  return isPrerelease(preferred) ? maxSemver(visible.filter(isPrerelease)) ?? stable : stable;
}

export function shippingView(inventory, versions, items, baseline) {
  const policy = indexMarketPolicy(readMarketPolicy(inventory.repoRoot && join(inventory.repoRoot, 'plugins/market-policy.json')));
  const published = new Set(items.filter(i => i.action === 'publish').map(i => i.plugin_id));
  const retained = new Set();
  const shipping = new Map();
  const packages = baseline?.visiblePackages ?? baseline?.packages;
  for (const [id, target] of versions) {
    if (published.has(id)) {
      shipping.set(id, target);
    } else {
      retained.add(id);
      const pkg = packages?.[id];
      shipping.set(id, pkg ? availableVersion(pkg, id, target, policy) : null);
    }
  }
  return { shipping, retained, published, policy };
}

export function checkReleaseDependencies(inventory, versions, deferredIds, baseline = null, items = null) {
  const view = items && shippingView(inventory, versions, items, baseline);
  const version = id => (view?.shipping ?? versions).get(id);
  const retained = view?.retained ?? deferredIds;
  const providers = indexProviders(inventory, version, retained, baseline);
  // A legacy archive's fallback edges must participate in the same closure
  // as signed edges. Only the changed releases and their reverse constraints
  // are reported, so an emergency withdrawal cannot block unrelated releases.
  const unavailable = unusableProviders(providers, view?.shipping ?? versions);
  const usable = id => unavailable.has(id) ? null : version(id);
  const issues = view && inventory.byId.has(AUTOMATIONS)
    ? checkAutomationRelease(items, baseline, view, inventory.trustedPublisherKeyIds, unavailable)
    : [];
  for (const { id } of inventory.officialPlugins) {
    const plugin = providers.plugins.get(id);
    if (retained.has(id) && !version(id)) continue;
    if (view?.published.has(id) && hiddenRelease(view.policy, id, version(id))) {
      issues.push({ code: 'BLOCK_HIDDEN_RELEASE', plugin_id: id, message: `Cannot publish hidden version ${version(id)}` });
    }
    for (const dep of plugin.dependencies ?? []) {
      // Keep reverse constraints for changed providers, including capabilities
      // removed by the new version. Unrelated changes must remain releasable
      // after an emergency withdrawal has stranded an existing consumer.
      if (retained.has(id)) {
        const candidates = providers.ids.get(dep.target) ?? [];
        const removed = view && [...view.published].some(provider =>
          Object.values(baseline?.packages?.[provider]?.dependency_metadata ?? {})
            .some(snapshot => snapshot.provides?.includes(dep.target)));
        if (!removed && ![...candidates].some(provider => !retained.has(provider))) continue;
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
      if (dep.optional || compatibleProviders(providers, dep, usable, plugin.id).length) continue;
      const candidates = [...(providers.ids.get(dep.target) ?? [])].filter(usable).map(id => `${id}@${version(id)}`);
      issues.push({
        code: candidates.length ? 'BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE' : 'BLOCK_MISSING_DEPENDENCY',
        plugin_id: plugin.id,
        message: `${plugin.id} requires ${dep.target} ${dep.version_range ?? ''}, incompatible with ${candidates.join(', ') || 'missing provider'}`,
      });
    }
  }
  return issues;
}

// Validate the signed projection without consulting unreleased workspace
// manifests. A legacy asset with unknown edges cannot prove that a new
// consumer is installable. It must first be re-indexed from the signed archive.
export function unavailableCatalogConsumers(index, targets = []) {
  const preferred = new Map(targets.map(({ id, version }) => [id, version]));
  const versions = new Map();
  const byId = new Map();
  const opaque = new Set();
  for (const pkg of index.packages) {
    const version = preferred.get(pkg.id) ?? pkg.version;
    const asset = pkg.versions.find(v => v.version === version);
    if (!asset) continue;
    if (!Array.isArray(asset.dependencies) || !Array.isArray(asset.provides)) opaque.add(pkg.id);
    versions.set(pkg.id, version);
    byId.set(pkg.id, { id: pkg.id, manifest: asset, dependencies: asset.dependencies ?? [] });
  }
  const providers = indexProviders({ byId }, id => versions.get(id), new Set());
  return unusableProviders(providers, versions, opaque);
}

// Construct the least set with a valid installation order. Removing only
// missing edges leaves mutual providers supporting one another indefinitely.
// Optional edges impose no installation requirement. A capability may be
// satisfied by any compatible provider that has already entered the set.
function unusableProviders(providers, versions, opaque = new Set()) {
  const available = new Map();
  const missing = new Map();
  const version = id => available.get(id);
  let changed;
  do {
    changed = false;
    for (const [id, selected] of versions) {
      if (!selected || available.has(id)) continue;
      const dependencies = providers.plugins.get(id)?.dependencies ?? [];
      const blocker = dependencies.find(dep => !dep.optional
        && !compatibleProviders(providers, dep, version, id).length);
      if (blocker) {
        missing.set(id, blocker.target);
      } else if (!opaque.has(id)) {
        missing.delete(id);
        available.set(id, selected);
        changed = true;
      }
    }
  } while (changed);
  return missing;
}
