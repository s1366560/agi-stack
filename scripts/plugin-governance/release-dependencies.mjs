// Resolve dependencies against the versions that will actually ship. The same
// rules apply before and after the release transaction, including client deferral.
import { join } from 'node:path';
import { AUTOMATIONS, COMPONENTS, checkAutomationRelease } from './automation-bundle.mjs';
import { hiddenRelease, indexMarketPolicy, readMarketPolicy } from './market-policy.mjs';
import { archiveReceipt } from './payload-probe.mjs';
import { compareSemver, isPrerelease, maxSemver, trySatisfiesRange, validateSemverRange } from './semver.mjs';

function targets(id, manifest) {
  return [id, ...(manifest?.provides ?? []),
    ...(manifest?.events?.handles ?? []).map(({ topic }) => `event:${topic}`)];
}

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
    const keys = targets(id, plugin.manifest);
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
    return version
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

// Resolve both ends of an upgrade. The new manifest alone cannot reveal
// which capabilities are about to disappear or which old callers require them.
function previousVersion(pkg, id, next, policy) {
  if (!pkg || !next) return null;
  // On retry a prefix of this batch can already be in the live index.
  // The staged version itself is never the predecessor.
  const known = [pkg.latest_stable_version, pkg.latest_prerelease_version,
    ...(pkg.exported_versions ?? []), ...Object.keys(pkg.version_digests ?? {})];
  const versions = known.filter(v => v && compareSemver(v, next) < 0 && !hiddenRelease(policy, id, v));
  const stable = maxSemver(versions.filter(v => !isPrerelease(v)));
  return isPrerelease(next) ? maxSemver(versions.filter(isPrerelease)) ?? stable : stable;
}

// Only an exact ledger binding can rule out a deleted reverse edge without
// reading the archive. The content digest includes the source manifest and
// omits the package version, so verify the version and receipt separately.
function unchangedSource(inventory, item, pkg, version) {
  const id = item.plugin_id;
  // The curated inventory only extracts catalog fields. It has no parsed
  // manifest from which to exclude a reverse dependency.
  if (!inventory.byId.get(id)?.manifest || pkg?.trusted !== true || pkg.corrupted
      || !inventory.trustedPublisherKeyIds?.includes(pkg.signer_key_id)
      || inventory.byId.get(id)?.version !== version || !/^[a-f0-9]{64}$/.test(pkg.content_digest)
      || pkg.content_digest !== item.content_digest) return false;
  return pkg.release_tag === `${id}@${version}` && /^[a-f0-9]{64}$/.test(pkg.archive_sha256)
    && pkg.archive_sha256 === archiveReceipt(pkg, version);
}

// Source-only bootstraps and local diff audits have no market to inspect.
// Once there is any publication evidence, even a single opaque retained
// release must be resolved or proven unrelated before applying changes.
function hasPublishedHistory(baseline, items) {
  return baseline?.live_index_sha256 || baseline?.source_format?.startsWith('dsh_')
    || items.some(i => i.payload_comparison)
    || Object.values(baseline?.packages ?? {}).some(p => p.release_tag || p.archive_sha256 || p.version_digests);
}

export function pinPublishedEdges(inventory, versions, baseline, items, inspectPublished) {
  const view = shippingView(inventory, versions, items, baseline);
  if (!view.published.size || !hasPublishedHistory(baseline, items)) return;
  const changed = new Set();
  const byId = new Map(items.map(item => [item.plugin_id, item]));
  const packages = { ...baseline.packages };
  for (const id of view.published) {
    const pkg = packages[id];
    const version = previousVersion(pkg, id, view.shipping.get(id), view.policy);
    let prior = pkg?.dependency_metadata?.[version];
    if (version && !prior) {
      const receipt = archiveReceipt(pkg, version) ? inspectPublished(id, version, pkg) ?? null : null;
      byId.get(id).previous_archive = receipt;
      prior = receipt?.dependency_metadata;
    }
    for (const key of [...targets(id, prior), ...targets(id, inventory.byId.get(id)?.manifest)]) changed.add(key);
  }

  // Reconstruct old edges before following them. In particular, a retained
  // provider's capability can have disappeared from this checkout already.
  const bundled = view.published.has(AUTOMATIONS) ? COMPONENTS : [];
  const unchanged = new Set();
  for (const id of view.retained) {
    const version = view.shipping.get(id);
    const pkg = packages[id];
    const item = byId.get(id);
    if (!version || (pkg?.dependency_metadata?.[version] && !bundled.includes(id))) continue;
    if (!bundled.includes(id) && unchangedSource(inventory, item, pkg, version)) {
      unchanged.add(id);
      continue;
    }
    // Without parity an apparently unrelated checkout can be hiding an
    // old required edge. Keep even the negative evidence in the plan.
    const archive = inspectPublished(id, version, pkg) ?? null;
    item.retained_archive = archive;
    if (archive) packages[id] = { ...pkg, dependency_metadata: { ...pkg.dependency_metadata,
      [version]: archive.dependency_metadata } };
  }
  const providers = indexProviders(inventory, id => view.shipping.get(id), view.retained, { packages });
  const relevant = new Set([...view.published, ...bundled]);
  for (const id of view.retained) {
    const affected = dep => changed.has(dep.target);
    if (providers.plugins.get(id)?.dependencies?.some(affected)
        || inventory.byId.get(id)?.dependencies?.some(affected)) relevant.add(id);
  }
  for (const id of relevant) {
    // Parity only exempts unrelated packages. For a real caller or provider
    // require the archive or a matching signed dependency snapshot.
    if (unchanged.has(id)) {
      byId.get(id).retained_archive = inspectPublished(id, view.shipping.get(id), packages[id]) ?? null;
    }
    const deps = providers.plugins.get(id)?.dependencies ?? [];
    for (const dep of deps) {
      for (const provider of providers.ids.get(dep.target) ?? []) {
        if (view.shipping.get(provider)) relevant.add(provider);
      }
    }
  }
}

// Recheck a retained archive against the currently visible version and digest
// during apply and dispatch. Never follow an unpublished checkout edge instead.
function withPinnedEdges(view, baseline, items, unverified, inventory, requireHistory) {
  const packages = { ...baseline?.packages };
  const enforce = requireHistory && view.published.size && hasPublishedHistory(baseline, items);
  for (const item of items) {
    const { plugin_id: id } = item;
    const retained = view.retained.has(id);
    const receipt = retained ? item.retained_archive : item.previous_archive;
    const pkg = (baseline?.visiblePackages ?? packages)[id];
    const version = retained ? view.shipping.get(id) : previousVersion(pkg, id, view.shipping.get(id), view.policy);
    if (receipt === undefined) {
      if (enforce && version && !pkg?.dependency_metadata?.[version]
          && (!retained || !unchangedSource(inventory, item, pkg, version))) unverified.add(id);
      continue;
    }
    const metadata = receipt?.dependency_metadata;
    if (!pkg || !version || version !== receipt?.version || pkg.corrupted || !pkg.trusted
        || !/^[a-f0-9]{64}$/.test(receipt.archive_sha256 ?? '')
        || receipt.archive_sha256 !== archiveReceipt(pkg, version)
        || !Array.isArray(metadata?.dependencies) || !Array.isArray(metadata?.provides)) {
      unverified.add(id);
      continue;
    }
    if (pkg.dependency_metadata?.[version]) continue;
    packages[id] = { ...pkg, dependency_metadata: { ...pkg.dependency_metadata, [version]: metadata } };
  }
  return { packages };
}

export function checkReleaseDependencies(inventory, versions, deferredIds, baseline = null, items = null, requireHistory = false) {
  const view = items && shippingView(inventory, versions, items, baseline);
  const version = id => (view?.shipping ?? versions).get(id);
  const retained = view?.retained ?? deferredIds;
  const unverified = new Set();
  const source = view ? withPinnedEdges(view, baseline, items, unverified, inventory, requireHistory) : baseline;
  const providers = indexProviders(inventory, version, retained, source);
  // A legacy archive's fallback edges must participate in the same closure
  // as signed edges. Only the changed releases and their reverse constraints
  // are reported, so an emergency withdrawal cannot block unrelated releases.
  const unavailable = unusableProviders(providers, view?.shipping ?? versions, unverified);
  for (const id of unverified) unavailable.set(id, 'unverified archive');
  const usable = id => unavailable.has(id) ? null : version(id);
  const issues = view && inventory.byId.has(AUTOMATIONS)
    ? checkAutomationRelease(items, baseline, view, inventory.trustedPublisherKeyIds, unavailable)
    : [];
  for (const id of inventory.byId.keys()) {
    const plugin = providers.plugins.get(id);
    if (retained.has(id) && !version(id)) continue;
    if (unverified.has(id)) {
      issues.push({ code: 'BLOCK_UNVERIFIED_DEPENDENCY', plugin_id: id,
        message: `Missing or unverifiable dependency archive for ${id}` });
    }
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
      if (dep.optional && unavailable.get(id) !== dep.target) continue;
      if (compatibleProviders(providers, dep, usable, plugin.id).length) {
        if (unavailable.get(id) !== dep.target) continue;
        issues.push({ code: 'BLOCK_PROVIDER_CONFLICT', plugin_id: plugin.id,
          message: `${plugin.id} cannot install ${dep.target} without a cycle or conflicting provider` });
        continue;
      }
      const candidates = [...(providers.ids.get(dep.target) ?? [])].filter(usable).map(id => `${id}@${version(id)}`);
      issues.push({
        code: candidates.length ? 'BLOCK_DEPENDENCY_RANGE_INCOMPATIBLE' : 'BLOCK_MISSING_DEPENDENCY',
        plugin_id: plugin.id,
        message: `${plugin.id} requires ${dep.target} ${dep.version_range ?? ''}, incompatible with ${candidates.join(', ') || 'missing provider'}`,
      });
    }
  }
  if (view) {
    const predecessors = new Map();
    for (const provider of view.published) {
      const pkg = source.packages[provider];
      const prior = previousVersion(pkg, provider, version(provider), view.policy);
      const previous = pkg?.dependency_metadata?.[prior];
      if (previous) predecessors.set(provider, { id: provider, version: prior, manifest: previous, dependencies: previous.dependencies });
      for (const id of retained) {
        if (!version(id)) continue;
        const target = lostBinding(providers.plugins.get(id), provider, previous, prior, providers, version);
        if (target && !issues.some(i => i.plugin_id === id)) {
          issues.push({ code: 'BLOCK_PROVIDER_TRANSITION', plugin_id: id,
            message: `${id} requires ${target} to remain available on ${provider}@${version(provider)}` });
        }
      }
    }
    const blocked = blockedOrder(predecessors, providers, version);
    if (blocked) issues.push({ code: 'BLOCK_PROVIDER_TRANSITION', plugin_id: blocked,
      message: `${blocked} requires a simultaneous provider and consumer transition` });
  }
  return issues;
}

// A batch still installs one package at a time. Old callers may have to
// change first. Conversely a new caller may need the new provider first.
// These ordering constraints also permit rollback in the reverse order.
function blockedOrder(previous, providers, version) {
  if (previous.size < 2) return;
  const prior = id => previous.get(id)?.version;
  const old = indexProviders({ byId: previous }, prior, new Set());
  const pending = new Map([...previous.keys()].map(id => [id, new Set()]));
  for (const [provider, original] of previous) {
    const next = providers.plugins.get(provider);
    for (const [id, consumer] of previous) {
      if (id === provider) continue;
      if (lostBinding(consumer, provider, original.manifest, prior(provider), providers, version)) {
        pending.get(provider).add(id);
      }
      if (lostBinding(providers.plugins.get(id), provider, next.manifest, version(provider), old, prior)) {
        pending.get(id).add(provider);
      }
    }
  }
  while (pending.size) {
    const ready = [...pending].find(([, dependencies]) => !dependencies.size);
    if (!ready) return pending.keys().next().value;
    pending.delete(ready[0]);
    for (const dependencies of pending.values()) dependencies.delete(ready[0]);
  }
}

// The host allows only one active provider. A catalog alternative cannot
// substitute for an installed binding during an independent replacement.
function lostBinding(consumer, provider, previous, prior, providers, version) {
  if (!previous || !consumer || consumer.id === provider) return;
  const oldTargets = targets(provider, previous);
  for (const dep of consumer.dependencies ?? []) {
    if (dep.optional || !oldTargets.includes(dep.target)) continue;
    const required = consumer.manifest?.delivery?.requires?.[dep.target];
    if (required !== undefined && previous.delivery?.provides?.[dep.target] !== required) continue;
    if (dep.version_range && !trySatisfiesRange(prior, dep.version_range).matched) continue;
    if (!compatibleProviders(providers, dep, version, consumer.id).includes(provider)) return dep.target;
  }
}

// Validate the signed projection without consulting unreleased workspace
// manifests. A legacy asset with unknown edges cannot prove that a new
// consumer is installable. It must first be re-indexed from the signed archive.
export function unavailableCatalogConsumers(index, targets = []) {
  return catalogGraph(index, targets).unavailable;
}

function catalogGraph(index, targets) {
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
  return { providers, versions, opaque, unavailable: unusableProviders(providers, versions, opaque) };
}

// Compare against previously published versions that are still visible in
// this same signed index. This isolates regressions from a provider update,
// allowing independent repairs and emergency withdrawals to proceed.
export function checkCatalogReleases(index, added, state) {
  if (!added.length) return;
  const { unavailable, providers, versions, opaque } = catalogGraph(index, added);
  const previous = [];
  for (const { id, version } of added) {
    if (opaque.has(id)) throw new Error(`${id}@${version} requires unavailable provider metadata`);
    if (unavailable.has(id)) throw new Error(`${id}@${version} requires unavailable provider ${unavailable.get(id)}`);
    const known = state?.packages?.[id]?.exported_versions;
    if (!known?.length) continue;
    const visible = index.packages.find(pkg => pkg.id === id).versions
      .map(asset => asset.version).filter(v => known.includes(v));
    const stable = maxSemver(visible.filter(v => !isPrerelease(v)));
    const prior = isPrerelease(version) ? maxSemver(visible.filter(isPrerelease)) ?? stable : stable;
    if (prior) previous.push({ id, version: prior });
  }
  if (!previous.length) return;
  const old = catalogGraph(index, previous);
  const before = old.unavailable;
  const predecessors = new Map(previous.filter(({ id }) => !before.has(id) && !old.opaque.has(id))
    .map(({ id, version }) => [id, { ...old.providers.plugins.get(id), version }]));
  const blocked = blockedOrder(predecessors, providers, id => versions.get(id));
  if (blocked) throw new Error(`${blocked} requires a simultaneous provider and consumer transition`);
  for (const { id: provider, version: prior } of previous) {
    const previousManifest = old.providers.plugins.get(provider).manifest;
    for (const [id, consumer] of providers.plugins) {
      if (added.some(item => item.id === id) || before.has(id)) continue;
      if (opaque.has(id) || old.opaque.has(provider)) {
        throw new Error(`${id}@${versions.get(id)} requires unavailable provider metadata for upgrade of ${provider}`);
      }
      const target = lostBinding(consumer, provider, previousManifest, prior, providers, key => versions.get(key));
      if (target) throw new Error(`${id}@${versions.get(id)} requires unavailable provider ${target} on ${provider}`);
    }
  }
  for (const [id, target] of unavailable) {
    const version = index.packages.find(pkg => pkg.id === id).version;
    if (!before.has(id) && state.packages[id]?.exported_versions?.includes(version)) {
      throw new Error(`${id}@${version} requires unavailable provider ${target}`);
    }
  }
}

// Absent or incompatible optional providers impose no constraints. When
// present and installable, the host walks them exactly like mandatory edges
// during cycle checks. Determine that set before resolving optional edges.
function unusableProviders(providers, versions, opaque = new Set()) {
  const required = solve(providers, versions, opaque, () => false);
  const eligible = id => required.has(id) || opaque.has(id) ? null : versions.get(id);
  // Do not strand an unrelated optional client of an unavailable chain.
  // Only optional edges that close a path to the caller constrain ordering.
  const cyclic = new Set();
  for (const [id, plugin] of providers.plugins) {
    for (const dep of plugin.dependencies ?? []) {
      if (!dep.optional) continue;
      const pending = new Set(compatibleProviders(providers, dep, eligible, id));
      for (const other of pending) {
        for (const edge of providers.plugins.get(other).dependencies ?? []) {
          for (const next of compatibleProviders(providers, edge, eligible, other)) pending.add(next);
        }
        if (pending.has(id)) {
          cyclic.add(dep);
          break;
        }
      }
    }
  }
  return solve(providers, versions, opaque, (_, dep) => cyclic.has(dep));
}

// A dependency tree must fit in one running host. Independent reachability
// of each edge is insufficient when two paths select different providers for
// the same capability. Try alternatives only when they can coexist with all
// earlier choices. Backtrack on conflict and stop at the first valid closure.
function solve(providers, versions, opaque, follows) {
  const missing = new Map();
  const version = id => opaque.has(id) ? null : versions.get(id);
  for (const [root, selected] of versions) {
    if (!selected || opaque.has(root)) continue;
    let blocker;
    function* install(id, ancestors, installed) {
      if (ancestors.has(id)) return;
      if (installed.has(id)) {
        yield installed;
        return;
      }
      const plugin = providers.plugins.get(id);
      const keys = targets(id, plugin?.manifest);
      if (keys.some(key => installed.has(key))) return;
      const bound = new Map(installed);
      for (const key of keys) bound.set(key, id);
      const path = new Set(ancestors).add(id);
      const dependencies = (plugin?.dependencies ?? []).filter(dep => !dep.optional || follows(id, dep));
      function* extend(i, current) {
        if (i === dependencies.length) {
          yield current;
          return;
        }
        const dep = dependencies[i];
        if (id === root) blocker = dep.target;
        for (const candidate of compatibleProviders(providers, dep, version, id)) {
          if (current.has(dep.target) && current.get(dep.target) !== candidate) continue;
          for (const next of install(candidate, path, current)) yield* extend(i + 1, next);
        }
      }
      yield* extend(0, bound);
    }
    if (install(root, new Set(), new Map()).next().done) missing.set(root, blocker);
  }
  return missing;
}
