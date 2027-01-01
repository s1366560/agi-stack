// Deterministic, content-addressed Release Planner and Markdown summary formatter.
import { checkReleaseDependencies } from './release-dependencies.mjs';
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { readFileSync } from 'node:fs';
import path from 'node:path';
import { isDeepStrictEqual } from 'node:util';
import { AUTOMATIONS, COMPONENTS } from './automation-bundle.mjs';
import { VERDICT } from './change-detector.mjs';
import { remainingChangeset } from './changesets.mjs';
import { evaluatePluginsClientReadiness } from './client-readiness.mjs';
import { auditPluginContractChange } from './contract-audit.mjs';
import { validatePolicyPackageOverrides } from './contract-continuity.mjs';
import {
  PRERELEASE_TAGS,
  bumpVersion,
  compareSemver,
  isPrerelease,
  maxBumpLevel,
  maxSemver,
  trySatisfiesRange,
} from './semver.mjs';

export const OUT_OF_SCOPE = 'DEFERRED_OUT_OF_SCOPE';
const BLOCKING_VERDICTS = new Set([
  VERDICT.BLOCK_REBUILD_NOISE,
  VERDICT.BLOCK_IMMUTABILITY_VIOLATION,
  VERDICT.BLOCK_SIGNER_MISMATCH,
  VERDICT.BLOCK_CORRUPTED_BASELINE,
  VERDICT.BLOCK_FROZEN_CURATED_DRIFT,
  VERDICT.BLOCK_EMPTY_BUMP,
  VERDICT.BLOCK_MISSING_CHANGE_IMPACT_EVIDENCE,
]);

function sha256(str) {
  return createHash('sha256').update(str).digest('hex');
}

export function computePlanSha256({
  scope = null,
  consumed_changesets = [],
  deferred_changesets = [],
  items = [],
  blockers = [],
}) {
  const canonicalPayload = {
    ...(scope ? { scope } : {}),
    schema_version: 1,
    consumed_changesets: [...consumed_changesets].map((c) => ({
      file: c.file,
      id: c.id,
      sha256: c.sha256,
      summary: c.summary,
      ...(c.plugin_ids ? { plugin_ids: c.plugin_ids } : {}),
    })),
    ...(deferred_changesets.length > 0
      ? {
        deferred_changesets: [...deferred_changesets].map((c) => ({
          file: c.file,
          id: c.id,
          sha256: c.sha256,
          summary: c.summary,
        })),
      }
      : {}),
    items: [...items]
      .sort((a, b) => a.plugin_id.localeCompare(b.plugin_id))
      .map((item) => ({
        plugin_id: item.plugin_id,
        origin: item.origin,
        action: item.action,
        verdict: item.verdict,
        from_version: item.from_version,
        to_version: item.to_version,
        bump_source: item.bump_source,
        ...(item.verdict === OUT_OF_SCOPE ? { retained_dependencies: item.retained_dependencies } : {}),
        prerelease: item.prerelease,
        content_digest: item.content_digest,
        ...(item.payload_comparison ? { payload_comparison: item.payload_comparison } : {}),
        missing_variants: item.missing_variants ?? [],
        ...(item.requires_client_first === true
          ? {
            requires_client_first: true,
            required_service_contracts: Object.fromEntries(
              Object.entries(item.required_service_contracts ?? {}).sort(([a], [b]) => a.localeCompare(b)),
            ),
            required_capabilities: [...(item.required_capabilities ?? [])].sort(),
            host_api_range: item.host_api_range ?? null,
            schema_version: item.schema_version ?? null,
            min_host_version: item.min_host_version ?? null,
            min_client_version: item.min_client_version ?? null,
          }
          : {}),
      })),
    blockers: [...blockers].map((b) => ({
      code: b.code,
      plugin_id: b.plugin_id,
      message: b.message,
    })),
  };
  return sha256(JSON.stringify(canonicalPayload));
}

function resolveAggregatedBump(pluginChanges) {
  const active = pluginChanges.filter((c) => c.bump !== 'none');
  const graduates = active.filter((c) => c.bump === 'graduate');
  const prereleases = active.filter((c) => c.bump === 'prerelease');
  const stables = active.filter((c) => c.bump === 'patch' || c.bump === 'minor' || c.bump === 'major');

  if (graduates.length > 0 && prereleases.length > 0) {
    return { error: 'Conflicting changesets: cannot combine prerelease and graduate in the same batch' };
  }
  if (graduates.length > 0 && stables.length > 0) {
    return { error: 'Conflicting changesets: cannot combine graduate with stable patch/minor/major bump in the same batch' };
  }
  if (graduates.length > 0) {
    return { level: 'graduate', prereleaseTag: null, targetLevel: 'patch', bumpSource: 'graduate' };
  }
  if (stables.length > 0 && prereleases.length === 0) {
    return {
      level: maxBumpLevel(stables.map((c) => c.bump)),
      prereleaseTag: null,
      targetLevel: 'patch',
      bumpSource: active.some((c) => c.revert_of) ? 'revert' : 'changeset',
    };
  }
  if (prereleases.length > 0) {
    const highestTag = prereleases.reduce((best, c) => {
      if (!best) return c.prerelease_tag;
      return PRERELEASE_TAGS.indexOf(c.prerelease_tag) > PRERELEASE_TAGS.indexOf(best) ? c.prerelease_tag : best;
    }, null);
    const highestTarget = maxBumpLevel([
      ...prereleases.map((c) => c.target_level ?? 'patch'), ...stables.map((c) => c.bump),
    ]);
    return {
      level: 'prerelease',
      prereleaseTag: highestTag,
      targetLevel: highestTarget === 'none' ? 'patch' : highestTarget,
      bumpSource: 'changeset',
    };
  }
  return { level: 'patch', prereleaseTag: null, targetLevel: 'patch', bumpSource: 'transitive' };
}

// A scoped release holds back whole changesets. The live dispatch still
// verifies each retained archive against the signed index and release state.
function validateSelection(only, inventory, changesets) {
  if (!Array.isArray(only) || !only.length || only.some(id => !id)) {
    throw new Error('--only requires a non-empty list of plugin IDs');
  }
  const selected = new Set(only);
  for (const id of selected) {
    if (!inventory.byId.has(id)) throw new Error(`Unknown plugin in --only: ${id}`);
  }
  const bundle = [AUTOMATIONS, ...COMPONENTS];
  if (inventory.byId.has(AUTOMATIONS) && bundle.some(id => selected.has(id)) && !bundle.every(id => selected.has(id))) {
    throw new Error(`Select the automation package and both components together: ${bundle.join(',')}`);
  }
  const grouped = changesets.files.flatMap(f => f.changes).filter(c => c.release_group && c.bump !== 'none');
  const groups = new Set(grouped.filter(c => selected.has(c.plugin_id)).map(c => c.release_group));
  const missing = grouped.find(c => groups.has(c.release_group) && !selected.has(c.plugin_id));
  if (missing) throw new Error(`Cannot partially select release group ${missing.release_group} with --only`);
  for (const file of changesets.files) {
    const included = file.changes.filter(c => selected.has(c.plugin_id));
    if (included.length && included.length !== file.changes.length) {
      throw new Error(`Selection would partially consume ${file.file}. Split the changeset or select all its plugins.`);
    }
  }
  return selected;
}

function retainedDependencies(plugin, version, digest, publishedDir) {
  if (!publishedDir) throw new Error(`Deferring ${plugin.id} requires --published-dir with the published archives`);
  const file = `${plugin.id}-${version}.agipkg`;
  if (/[\\/]/.test(file)) throw new Error('Invalid archive name');
  const bytes = readFileSync(path.join(publishedDir, file));
  if (sha256(bytes) !== digest) throw new Error(`Published archive digest mismatch for ${file}`);
  const manifest = JSON.parse(execFileSync('tar', ['-xzOf', '-', 'agistack-plugin.json'], {
    input: bytes, encoding: 'utf8', maxBuffer: 1024 * 1024,
  }));
  if (manifest.id !== plugin.id || manifest.version !== version) throw new Error(`Archive identity mismatch for ${file}`);
  const dependencies = manifest.dependencies ?? [];
  if (!isDeepStrictEqual(dependencies, plugin.dependencies)) {
    throw new Error(`Cannot defer ${plugin.id}: dependency metadata differs from the published archive`);
  }
  return dependencies;
}

export function buildReleasePlan({
  scope = null,
  inventory,
  graph,
  baseline,
  changesets,
  detections,
  mode = 'plan',
  sourceSha = null,
  strictNoManualVersionBump = false,
  enforceContractAudit = false,
  hostCompatibilityPolicy = null,
  clientReleases = null,
  trustedClientKeys = null,
  only = null,
  publishedDir = null,
}) {
  if (scope && only !== null) throw new Error('Conflicting release scope');
  const selected = only === null ? null : validateSelection(only, inventory, changesets);
  if (scope && inventory.byId.has(AUTOMATIONS)) {
    if (COMPONENTS.some(id => scope.plugin_ids.includes(id)) && !scope.plugin_ids.includes(AUTOMATIONS)) {
      throw new Error(`A component release must regenerate ${AUTOMATIONS}`);
    }
  }
  const blockers = [];
  const warnings = [];
  const items = [];
  const baselinePackages = baseline?.packages ?? {};
  const plannedVersions = new Map();
  const reusableVersionByPlugin = new Map();
  const runContractAudit = enforceContractAudit === true || Array.isArray(clientReleases);

  if (clientReleases !== null && clientReleases !== undefined && !Array.isArray(clientReleases)) {
    blockers.push({
      code: 'BLOCK_INVALID_CLIENT_RELEASES',
      plugin_id: '*',
      message: 'clientReleases must be an array when supplied',
    });
  }
  if (runContractAudit && hostCompatibilityPolicy) {
    blockers.push(...validatePolicyPackageOverrides(hostCompatibilityPolicy));
  }

  for (const plugin of inventory.allPlugins) {
    const node = graph.nodes.get(plugin.id);
    let det = detections.get(plugin.id);
    // Reusing the envelope when a component ships would strand adopted profiles
    // on their old version. Never override a blocking detection or an explicit bump.
    if (plugin.id === AUTOMATIONS && [VERDICT.REUSE_PUBLISHED, VERDICT.REUSE_NOOP_DIFF].includes(det.verdict)
      && COMPONENTS.some((id) => [VERDICT.PLAN_BUMP, VERDICT.PLAN_INITIAL, VERDICT.PLAN_TRANSITIVE_PATCH].includes(detections.get(id)?.verdict))) {
      det = { ...det, verdict: VERDICT.PLAN_TRANSITIVE_PATCH, checksumsSha256: null,
        reasons: ['A signed automation component is being released'] };
    }
    const basePkg = baselinePackages[plugin.id] ?? null;
    const pluginChanges = changesets?.byPlugin?.get(plugin.id) ?? [];

    for (const w of det.warnings ?? []) {
      if (strictNoManualVersionBump && w.code === 'WARN_MANUAL_VERSION_EDIT') {
        blockers.push({ code: 'BLOCK_MANUAL_VERSION_EDIT', plugin_id: plugin.id, message: w.message });
      } else {
        warnings.push(w);
      }
    }

    for (const err of plugin.versionParityErrors ?? []) {
      blockers.push({ code: 'BLOCK_VERSION_PARITY_SKEW', plugin_id: plugin.id, message: err });
    }

    if (plugin.hostApiRange && inventory.toolchain.hostApiVersion) {
      const apiCheck = trySatisfiesRange(inventory.toolchain.hostApiVersion, plugin.hostApiRange);
      if (!apiCheck.ok) {
        blockers.push({
          code: 'BLOCK_INVALID_SEMVER_RANGE',
          plugin_id: plugin.id,
          message: `${plugin.id} declares invalid host_api range '${plugin.hostApiRange}': ${apiCheck.error}`,
        });
      } else if (!apiCheck.matched && plugin.origin === 'official') {
        blockers.push({
          code: 'BLOCK_HOST_API_INCOMPATIBLE',
          plugin_id: plugin.id,
          message: `${plugin.id} requires host_api '${plugin.hostApiRange}' incompatible with workspace '${inventory.toolchain.hostApiVersion}'`,
        });
      }
    }

    const publishedFloor = basePkg
      ? maxSemver([
        basePkg.latest_stable_version,
        basePkg.latest_prerelease_version,
        ...(Array.isArray(basePkg.exported_versions) ? basePkg.exported_versions : []),
      ])
      : null;
    const reusableVersion = (isPrerelease(plugin.version)
      ? (basePkg?.latest_prerelease_version ?? basePkg?.validated_version ?? basePkg?.latest_stable_version)
      : (basePkg?.latest_stable_version ?? basePkg?.validated_version ?? basePkg?.latest_prerelease_version))
      ?? publishedFloor
      ?? plugin.version;
    reusableVersionByPlugin.set(plugin.id, basePkg ? reusableVersion : null);
    const fromVersion = publishedFloor ?? plugin.version;

    if (BLOCKING_VERDICTS.has(det.verdict)) {
      blockers.push({
        code: det.verdict,
        plugin_id: plugin.id,
        message: det.reasons.join('; '),
      });
      items.push({
        plugin_id: plugin.id,
        origin: plugin.origin,
        action: 'blocked',
        verdict: det.verdict,
        from_version: fromVersion,
        to_version: fromVersion,
        bump_source: 'none',
        prerelease: isPrerelease(fromVersion),
        input_digest: node.inputDigest,
        content_digest: node.contentDigest,
        expected_checksums_sha256: det.checksumsSha256 ?? null,
        missing_variants: det.missingVariants ?? [],
        trigger_reasons: det.reasons,
      });
      plannedVersions.set(plugin.id, fromVersion);
      continue;
    }

    if (scope && !scope.plugin_ids.includes(plugin.id)) {
      const retained = basePkg ? reusableVersion : null;
      items.push({
        plugin_id: plugin.id, origin: plugin.origin, action: 'deferred_not_selected',
        verdict: 'NOT_SELECTED', from_version: retained, to_version: retained, bump_source: 'none',
        prerelease: Boolean(retained && isPrerelease(retained)), input_digest: node.inputDigest,
        content_digest: node.contentDigest, expected_checksums_sha256: basePkg?.checksums_sha256 ?? null,
        missing_variants: [], trigger_reasons: ['outside_release_scope'],
      });
      plannedVersions.set(plugin.id, retained);
      continue;
    }

    // Pin the old version even when this checkout has changed. This makes
    // no claim that a rebuild (including native variants) would be identical.
    if (selected && !selected.has(plugin.id)
        && [VERDICT.PLAN_INITIAL, VERDICT.PLAN_BUMP, VERDICT.PLAN_TRANSITIVE_PATCH, VERDICT.PENDING_MATRIX_VERIFY].includes(det.verdict)) {
      const digest = basePkg?.version_digests?.[reusableVersion]
        ?? (reusableVersion === (basePkg?.latest_stable_version ?? basePkg?.latest_prerelease_version) ? basePkg?.archive_sha256 : null);
      if (plugin.origin !== 'official' || !/^[a-f0-9]{64}$/.test(digest ?? '') || reusableVersion !== plugin.version) {
        throw new Error(`Cannot defer ${plugin.id} without a published archive for the current version`);
      }
      det = {
        ...det, verdict: OUT_OF_SCOPE, checksumsSha256: basePkg.checksums_sha256,
        retainedDependencies: retainedDependencies(plugin, reusableVersion, digest, publishedDir),
        reasons: [`Retain published ${plugin.id}@${reusableVersion} outside this release`],
      };
    }

    if (det.verdict === VERDICT.PENDING_MATRIX_VERIFY || det.verdict === VERDICT.PENDING_CURATED_VERIFY) {
      if (mode !== 'pr-precheck') {
        blockers.push({
          code: det.verdict,
          plugin_id: plugin.id,
          message: det.reasons.join('; '),
        });
      } else {
        warnings.push({
          code: det.verdict,
          plugin_id: plugin.id,
          message: det.reasons.join('; '),
        });
      }
      items.push({
        plugin_id: plugin.id,
        origin: plugin.origin,
        action: det.verdict === VERDICT.PENDING_CURATED_VERIFY ? 'pending_curated_verify' : 'pending_matrix_verify',
        verdict: det.verdict,
        from_version: fromVersion,
        to_version: fromVersion,
        bump_source: 'none',
        prerelease: isPrerelease(fromVersion),
        input_digest: node.inputDigest,
        content_digest: node.contentDigest,
        expected_checksums_sha256: det.checksumsSha256 ?? null,
        missing_variants: det.missingVariants ?? [],
        trigger_reasons: det.reasons,
      });
      plannedVersions.set(plugin.id, fromVersion);
      continue;
    }

    if (det.verdict === VERDICT.REUSE_PUBLISHED || det.verdict === VERDICT.REUSE_NOOP_DIFF || det.verdict === OUT_OF_SCOPE) {
      items.push({
        plugin_id: plugin.id,
        origin: plugin.origin,
        action: 'reuse',
        verdict: det.verdict,
        ...(det.verdict === OUT_OF_SCOPE ? { retained_dependencies: det.retainedDependencies } : {}),
        from_version: reusableVersion,
        to_version: reusableVersion,
        bump_source: 'none',
        prerelease: isPrerelease(reusableVersion),
        input_digest: node.inputDigest,
        content_digest: node.contentDigest,
        expected_checksums_sha256: det.checksumsSha256 ?? basePkg?.checksums_sha256 ?? null,
        missing_variants: [],
        trigger_reasons: det.reasons,
      });
      plannedVersions.set(plugin.id, reusableVersion);
      continue;
    }

    if (det.verdict === VERDICT.PLAN_INITIAL) {
      let contractMeta = {};
      if (runContractAudit && plugin.origin === 'official' && plugin.manifest) {
        const audit = auditPluginContractChange({
          manifest: plugin.manifest,
          baselinePackage: null,
          hostCompatibilityPolicy,
        });
        if (audit.blocked) {
          blockers.push({ code: audit.code, plugin_id: plugin.id, message: audit.message });
          items.push({
            plugin_id: plugin.id,
            origin: plugin.origin,
            action: 'blocked',
            verdict: audit.code,
            from_version: null,
            to_version: plugin.version,
            bump_source: 'none',
            prerelease: isPrerelease(plugin.version),
            input_digest: node.inputDigest,
            content_digest: node.contentDigest,
            expected_checksums_sha256: det.checksumsSha256 ?? null,
            missing_variants: det.missingVariants ?? [],
            trigger_reasons: [audit.message],
            contract_fingerprint: audit.fingerprint,
          });
          plannedVersions.set(plugin.id, plugin.version);
          continue;
        }
        contractMeta = {
          requires_client_first: audit.requiresClientFirst,
          contract_fingerprint: audit.fingerprint,
          required_service_contracts: audit.requiredContracts,
          required_capabilities: audit.requiredCapabilities,
          host_api_range: audit.hostApi,
          schema_version: audit.schemaVersion,
          ...(audit.minHostVersion ? { min_host_version: audit.minHostVersion } : {}),
          ...(audit.minClientVersion ? { min_client_version: audit.minClientVersion } : {}),
        };
      }
      items.push({
        plugin_id: plugin.id,
        origin: plugin.origin,
        action: 'publish',
        verdict: det.verdict,
        from_version: null,
        to_version: plugin.version,
        bump_source: 'initial',
        prerelease: isPrerelease(plugin.version),
        input_digest: node.inputDigest,
        content_digest: node.contentDigest,
        expected_checksums_sha256: det.checksumsSha256 ?? null,
        missing_variants: det.missingVariants ?? [],
        trigger_reasons: det.reasons,
        ...contractMeta,
      });
      plannedVersions.set(plugin.id, plugin.version);
      continue;
    }

    const agg = resolveAggregatedBump(pluginChanges);
    if (agg.error) {
      blockers.push({ code: 'BLOCK_CONFLICTING_CHANGESETS', plugin_id: plugin.id, message: agg.error });
      items.push({
        plugin_id: plugin.id,
        origin: plugin.origin,
        action: 'blocked',
        verdict: 'BLOCK_CONFLICTING_CHANGESETS',
        from_version: fromVersion,
        to_version: fromVersion,
        bump_source: 'none',
        prerelease: isPrerelease(fromVersion),
        input_digest: node.inputDigest,
        content_digest: node.contentDigest,
        expected_checksums_sha256: det.checksumsSha256 ?? null,
        missing_variants: det.missingVariants ?? [],
        trigger_reasons: [agg.error],
      });
      plannedVersions.set(plugin.id, fromVersion);
      continue;
    }

    // Schema version upgrade (e.g. 2.1 -> 2.2) requires at least a minor bump (including prerelease targets)
    if (basePkg?.schema_version && basePkg.schema_version !== plugin.schemaVersion) {
      if (agg.level === 'patch') {
        agg.level = 'minor';
      } else if (agg.level === 'prerelease' && agg.targetLevel === 'patch') {
        agg.targetLevel = 'minor';
      }
    }

    let toVersion;
    try {
      toVersion = bumpVersion({
        current: plugin.version,
        publishedFloor,
        level: agg.level,
        prereleaseTag: agg.prereleaseTag,
        targetLevel: agg.targetLevel,
      });
    } catch (err) {
      blockers.push({
        code: 'BLOCK_VERSION_CALCULATION',
        plugin_id: plugin.id,
        message: err instanceof Error ? err.message : String(err),
      });
      plannedVersions.set(plugin.id, fromVersion);
      continue;
    }

    let contractMeta = {};
    if (runContractAudit && plugin.origin === 'official' && plugin.manifest) {
      const audit = auditPluginContractChange({
        manifest: plugin.manifest,
        baselinePackage: basePkg,
        hostCompatibilityPolicy,
        targetVersion: toVersion,
      });
      if (audit.blocked) {
        blockers.push({ code: audit.code, plugin_id: plugin.id, message: audit.message });
        items.push({
          plugin_id: plugin.id,
          origin: plugin.origin,
          action: 'blocked',
          verdict: audit.code,
          from_version: fromVersion,
          to_version: fromVersion,
          bump_source: 'none',
          prerelease: isPrerelease(fromVersion),
          input_digest: node.inputDigest,
          content_digest: node.contentDigest,
          expected_checksums_sha256: det.checksumsSha256 ?? null,
          missing_variants: det.missingVariants ?? [],
          trigger_reasons: [audit.message],
          contract_fingerprint: audit.fingerprint,
        });
        plannedVersions.set(plugin.id, fromVersion);
        continue;
      }
      contractMeta = {
        requires_client_first: audit.requiresClientFirst,
        contract_fingerprint: audit.fingerprint,
        required_service_contracts: audit.requiredContracts,
        required_capabilities: audit.requiredCapabilities,
        host_api_range: audit.hostApi,
        schema_version: audit.schemaVersion,
        ...(audit.minHostVersion ? { min_host_version: audit.minHostVersion } : {}),
        ...(audit.minClientVersion ? { min_client_version: audit.minClientVersion } : {}),
      };
    }

    if (publishedFloor && compareSemver(toVersion, publishedFloor) <= 0) {
      blockers.push({
        code: 'BLOCK_NON_MONOTONIC_VERSION',
        plugin_id: plugin.id,
        message: `Planned version ${toVersion} is not strictly greater than published floor ${publishedFloor}`,
      });
    }

    items.push({
      plugin_id: plugin.id,
      origin: plugin.origin,
      action: 'publish',
      verdict: det.verdict,
      from_version: fromVersion,
      to_version: toVersion,
      bump_source: agg.bumpSource,
      prerelease: isPrerelease(toVersion),
      input_digest: node.inputDigest,
      content_digest: node.contentDigest,
      expected_checksums_sha256: det.checksumsSha256 ?? null,
      missing_variants: det.missingVariants ?? [],
      trigger_reasons: det.reasons,
      ...contractMeta,
    });
    plannedVersions.set(plugin.id, toVersion);
  }

  for (const item of items) {
    const comparison = detections.get(item.plugin_id)?.comparison;
    if (comparison) item.payload_comparison = comparison;
  }
  let deferredPluginIds = new Set();
  if (Array.isArray(clientReleases)) {
    const readiness = evaluatePluginsClientReadiness({
      items,
      inventory,
      changesets,
      reusableVersionByPlugin,
      baseline,
      clientReleases,
      trustedKeys: trustedClientKeys ?? {},
    });
    deferredPluginIds = readiness.deferredPluginIds;
    for (const item of items) {
      if (deferredPluginIds.has(item.plugin_id)) {
        plannedVersions.set(item.plugin_id, item.to_version);
      }
    }
  }

  const unselected = items.filter(item => item.action === 'deferred_not_selected');
  if (items.some(item => item.plugin_id === AUTOMATIONS && item.action === 'publish')) {
    for (const id of COMPONENTS) {
      if (!plannedVersions.get(id)) blockers.push({ code: 'BLOCK_MISSING_PUBLISHED_RELEASE', plugin_id: id,
        message: `Cannot bundle ${AUTOMATIONS} without a published or staged release of ${id}` });
    }
  }
  for (const item of unselected) deferredPluginIds.add(item.plugin_id);
  blockers.push(...checkReleaseDependencies(inventory, plannedVersions, deferredPluginIds, baseline));

  items.sort((a, b) => a.plugin_id.localeCompare(b.plugin_id));
  const consumedChangesets = [];
  const deferredChangesets = [];
  for (const f of changesets?.files ?? []) {
    const entry = {
      file: f.file,
      id: f.id,
      sha256: f.sha256,
      summary: f.summary,
    };
    if (selected && f.changes.some(c => !selected.has(c.plugin_id))) {
      deferredChangesets.push(entry);
      continue;
    }
    const deferred = f.changes.filter((c) => deferredPluginIds.has(c.plugin_id));
    const consumed = f.changes.filter((c) => !deferredPluginIds.has(c.plugin_id));
    if (!deferred.length) consumedChangesets.push(entry);
    else if (!consumed.length) deferredChangesets.push(entry);
    else {
      consumedChangesets.push({ ...entry, plugin_ids: [...new Set(consumed.map((c) => c.plugin_id))].sort() });
      deferredChangesets.push({ ...entry, sha256: sha256(remainingChangeset(f.document, deferredPluginIds)) });
    }
  }

  // Content-addressed hash excludes sourceSha and timestamps (AGENTS.md L12 compliant)
  const planSha256 = computePlanSha256({
    scope,
    consumed_changesets: consumedChangesets,
    deferred_changesets: deferredChangesets,
    items,
    blockers,
  });
  const publishCount = items.filter((i) => i.action === 'publish').length;
  const reuseCount = items.filter((i) => i.action === 'reuse').length;
  const pendingCount = items.filter((i) => i.action === 'pending_matrix_verify').length;
  const pendingCuratedCount = items.filter((i) => i.action === 'pending_curated_verify').length;
  const deferredCount = items.filter((i) => i.action === 'deferred_waiting_for_client').length;

  let status;
  if (blockers.length > 0) status = 'BLOCKED';
  else if (mode === 'pr-precheck') status = 'PR_PRECHECK_OK';
  else if (!publishCount && consumedChangesets.length && items.some((item) => item.verdict === VERDICT.REUSE_NOOP_DIFF)) status = 'READY';
  else if (publishCount === 0 && deferredCount > 0) status = 'DEFERRED_WAITING_FOR_CLIENT';
  else if (publishCount === 0) status = 'NO_CHANGES';
  else status = 'READY';

  return {
    schema_version: 1,
    mode,
    ...(scope ? { scope } : {}),
    status,
    plan_id: `plan-${planSha256.slice(0, 12)}`,
    plan_sha256: planSha256,
    base_source_sha: sourceSha,
    consumed_changesets: consumedChangesets,
    ...(deferredChangesets.length > 0 ? { deferred_changesets: deferredChangesets } : {}),
    summary: {
      total: items.length,
      publish: publishCount,
      reuse: reuseCount,
      ...(unselected.length ? { deferred_not_selected: unselected.length } : {}),
      ...(deferredCount > 0 ? { deferred_waiting_for_client: deferredCount } : {}),
      pending_matrix_verify: pendingCount,
      ...(pendingCuratedCount > 0 ? { pending_curated_verify: pendingCuratedCount } : {}),
      blocked: blockers.length,
      warnings: warnings.length,
    },
    items,
    blockers,
    warnings,
  };
}

export function formatPlanMarkdown(plan) {
  const lines = [
    `## Plugin Release Plan (${plan.mode})`,
    '',
    `- **Status**: \`${plan.status}\``,
    `- **Plan ID**: \`${plan.plan_id}\` (\`${plan.plan_sha256.slice(0, 16)}\`)`,
    `- **Counts**: publish=${plan.summary.publish}, reuse=${plan.summary.reuse}, pending_matrix=${plan.summary.pending_matrix_verify}, blocked=${plan.summary.blocked}, warnings=${plan.summary.warnings}`,
    '',
    '| Plugin | Action | Verdict | Version | Reasons |',
    '| :--- | :--- | :--- | :--- | :--- |',
  ];
  for (const item of plan.items) {
    const ver = item.action === 'publish'
      ? `${item.from_version ?? '(new)'} -> ${item.to_version}`
      : item.to_version;
    lines.push(`| \`${item.plugin_id}\` | \`${item.action}\` | \`${item.verdict}\` | \`${ver}\` | ${item.trigger_reasons.join('; ')} |`);
  }
  if (plan.blockers.length > 0) {
    lines.push('', '### Blockers');
    for (const b of plan.blockers) lines.push(`- \`${b.code}\` (\`${b.plugin_id}\`): ${b.message}`);
  }
  if (plan.warnings.length > 0) {
    lines.push('', '### Warnings');
    for (const w of plan.warnings) lines.push(`- \`${w.code}\` (\`${w.plugin_id}\`): ${w.message}`);
  }
  return `${lines.join('\n')}\n`;
}
