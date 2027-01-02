// Stage 4B plan-driven publication dispatcher for Plugin Market Index and plugin-programs.
// Cryptographically verifies live signed v2/index.json (when signature provided/required)
// and determines whether main should execute an unfulfilled Unified Release PR plan
// (building/signing/publishing strictly unfulfilled action=publish targets) or reuse all
// verified published packages without re-packing unpublished dev-PR workspace changes.
import { restrictedMcp } from './restricted-mcp.mjs';
import { availableVersion } from './release-dependencies.mjs';
import { isDeferred } from './changesets.mjs';
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { AUTOMATIONS, COMPONENTS, automationArchiveDigest } from './automation-bundle.mjs';
import { normalizeBaselineDocument } from './baseline.mjs';
import { assertIndexGeneration, EMPTY_POLICY, hiddenRelease, indexMarketPolicy, readMarketPolicy } from './market-policy.mjs';
import { checkComparisons } from './payload-probe.mjs';
import { resolvePluginGraph } from './dependency-graph.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { verifyReleasePlan } from './plan-validator.mjs';
import {
  loadReleaseState,
  loadTrustedKeyBuffers,
  validateReleaseStateAgainstPlan,
  validateReleaseStateIntegrity,
  verifyDetachedEd25519Signature,
} from './release-state.mjs';
import { compareSemver, isPrerelease, maxSemver } from './semver.mjs';
import { computePlanSha256 } from './version-planner.mjs';

export const DISPATCH_MODE = Object.freeze({
  EXECUTE_RELEASE_PLAN: 'EXECUTE_RELEASE_PLAN',
  INDEX_ONLY_REUSE_PUBLISHED: 'INDEX_ONLY_REUSE_PUBLISHED',
  PLAN_ALREADY_FULFILLED_INDEX_ONLY: 'PLAN_ALREADY_FULFILLED_INDEX_ONLY',
  BLOCKED: 'BLOCKED',
});

// Keep withdrawn versions in version allocation without ever listing them as reusable downloads.
function allocationBaseline(live, state, distribution) {
  const packages = { ...live.packages };
  for (const [id, previous] of Object.entries(state.packages)) {
    const hidden = (previous.exported_versions ?? []).filter(version =>
      hiddenRelease(distribution, id, version)?.archive_sha256 === expectedStateArchiveSha(state, id, version)
      && expectedStateArchiveSha(state, id, version));
    if (!hidden.length) continue;
    const visible = packages[id];
    const versions = [...new Set([...(visible?.exported_versions ?? []), ...hidden])];
    packages[id] = {
      ...(visible ?? previous),
      exported_versions: versions,
      latest_stable_version: maxSemver(versions.filter(v => !isPrerelease(v))),
      latest_prerelease_version: maxSemver(versions.filter(v => isPrerelease(v))),
    };
  }
  // Keep the signed download set separate from historical version floors.
  return { ...live, packages, visiblePackages: live.packages };
}

function buildPublishedAssetIndex(githubReleases) {
  if (!Array.isArray(githubReleases)) return null;
  const byTag = new Map();
  for (const rel of githubReleases) {
    if (!rel || rel.draft === true) continue;
    const tag = String(rel.tag_name ?? '');
    if (!tag) continue;
    if (!byTag.has(tag)) byTag.set(tag, new Set());
    for (const asset of rel.assets ?? []) {
      const name = String(asset?.name ?? '');
      if (name.endsWith('.agipkg') && (asset.state === undefined || asset.state === 'uploaded')) {
        byTag.get(tag).add(name);
      }
    }
  }
  return byTag;
}

function isReleaseInGithubReleases(pluginId, version, publishedAssetsByTag) {
  if (!publishedAssetsByTag) return null;
  return Boolean(publishedAssetsByTag.get(`${pluginId}@${version}`)?.has(`${pluginId}-${version}.agipkg`));
}

function isReleasePublishedInLive(pluginId, version, liveBaseline, publishedAssetsByTag, trustedKeyIds) {
  const livePkg = liveBaseline?.packages?.[pluginId];
  if (!livePkg || livePkg.corrupted === true || livePkg.trusted === false) return false;
  if (!livePkg.signer_key_id || !trustedKeyIds.has(livePkg.signer_key_id)) return false;
  const versions = Array.isArray(livePkg.exported_versions) ? livePkg.exported_versions : [];
  if (!versions.includes(version)) return false;
  if (publishedAssetsByTag && !isReleaseInGithubReleases(pluginId, version, publishedAssetsByTag)) {
    return false;
  }
  return true;
}

function receiptVersionForStateEntry(pluginId, statePkg) {
  if (typeof statePkg?.release_tag === 'string' && statePkg.release_tag.startsWith(`${pluginId}@`)) {
    const fromTag = statePkg.release_tag.slice(pluginId.length + 1);
    if (fromTag) return fromTag;
  }
  return statePkg?.latest_stable_version ?? statePkg?.latest_prerelease_version ?? null;
}

function buildReuseTargetsFromState(releaseState, extraTargets = []) {
  const byTag = new Map();
  for (const id of Object.keys(releaseState.packages).sort()) {
    const pkg = releaseState.packages[id];
    const receiptVer = receiptVersionForStateEntry(id, pkg);
    const versions = pkg.kind === 'curated'
      ? [...new Set(pkg.exported_versions ?? [])].sort((a, b) => compareSemver(b, a))
      : [...new Set([...(pkg.exported_versions ?? []), pkg.latest_stable_version, pkg.latest_prerelease_version, receiptVer].filter(Boolean))]
        .sort((a, b) => compareSemver(b, a));
    for (const version of versions) {
      const tag = `${id}@${version}`;
      byTag.set(tag, {
        plugin_id: id,
        origin: pkg.kind,
        version,
        tag,
        pkg_file: `${id}-${version}.agipkg`,
      });
    }
  }
  for (const extra of extraTargets) {
    byTag.set(extra.tag, extra);
  }
  return [...byTag.values()].sort(
    (a, b) => a.plugin_id.localeCompare(b.plugin_id) || compareSemver(b.version, a.version),
  );
}

function buildLiveShaByTag(parsedV2) {
  const byTag = new Map();
  for (const pkg of parsedV2?.packages ?? []) {
    if (!pkg || typeof pkg.id !== 'string') continue;
    for (const v of pkg.versions ?? []) {
      if (typeof v?.version === 'string' && typeof v?.sha256 === 'string') {
        byTag.set(`${pkg.id}@${v.version}`, v.sha256.toLowerCase());
      }
    }
  }
  return byTag;
}

export function expectedStateArchiveSha(releaseState, pluginId, version) {
  const statePkg = releaseState?.packages?.[pluginId];
  if (!statePkg || typeof statePkg !== 'object') return null;
  if (statePkg.version_digests && typeof statePkg.version_digests[version] === 'string') {
    return statePkg.version_digests[version].toLowerCase();
  }
  // Bind top-level archive_sha256 strictly to its recorded release_tag version (never
  // mis-attributing a prerelease receipt to latest_stable_version or vice versa).
  const receiptVer = receiptVersionForStateEntry(pluginId, statePkg);
  if (version === receiptVer && typeof statePkg.archive_sha256 === 'string') {
    return statePkg.archive_sha256.toLowerCase();
  }
  return null;
}

function verifyReuseTargetsLive(
  reuseTargets,
  liveBaseline,
  publishedAssetsByTag,
  trustedKeyIds,
  { liveShaByTag = null, releaseState = null } = {},
) {
  const blockers = [];
  const indexRepairTargets = [];
  for (const target of reuseTargets) {
    const livePkg = liveBaseline?.packages?.[target.plugin_id] ?? null;
    const inLiveVersions = Boolean(livePkg?.exported_versions?.includes(target.version));
    if (
      livePkg
      && (livePkg.corrupted === true
        || livePkg.trusted === false
        || !livePkg.signer_key_id
        || !trustedKeyIds.has(livePkg.signer_key_id))
    ) {
      blockers.push({
        code: 'BLOCK_MISSING_PUBLISHED_RELEASE',
        plugin_id: target.plugin_id,
        message: `Published release ${target.tag} (${target.pkg_file}) has untrusted or corrupted entry in live v2 index`,
      });
      continue;
    }
    if (publishedAssetsByTag) {
      if (!isReleaseInGithubReleases(target.plugin_id, target.version, publishedAssetsByTag)) {
        blockers.push({
          code: 'BLOCK_MISSING_PUBLISHED_RELEASE',
          plugin_id: target.plugin_id,
          message: `Published release ${target.tag} (${target.pkg_file}) is missing from GitHub Releases`,
        });
        continue;
      }
      if (!inLiveVersions) {
        // Immutable GitHub Release asset still exists; allow index-only regeneration where
        // `agistack-host plugin index-gen` independently verifies every .agipkg signature.
        indexRepairTargets.push(target.tag);
        continue;
      }
    } else if (!inLiveVersions) {
      blockers.push({
        code: 'BLOCK_MISSING_PUBLISHED_RELEASE',
        plugin_id: target.plugin_id,
        message: `Published release ${target.tag} (${target.pkg_file}) is missing, untrusted, or corrupted in live index/GitHub Releases`,
      });
      continue;
    }
    if (liveShaByTag && releaseState) {
      const liveSha = liveShaByTag.get(target.tag) ?? null;
      const stateSha = expectedStateArchiveSha(releaseState, target.plugin_id, target.version);
      if (liveSha && stateSha && liveSha !== stateSha) {
        blockers.push({
          code: 'BLOCK_RELEASE_STATE_LIVE_DIGEST_MISMATCH',
          plugin_id: target.plugin_id,
          message: `market/release-state.json digest (${stateSha}) for ${target.tag} does not match live signed v2/index.json (${liveSha})`,
        });
      }
    }
  }
  return { blockers, indexRepairTargets };
}

export function evaluatePublishDispatch({
  repoRoot,
  liveV2Index = null,
  v2Bytes = null,
  v2SigBytes = null,
  requireV2Signature = false,
  trustedKeysPath = null,
  releaseStatePath = 'market/release-state.json',
  planPath = 'market/release-plan.json',
  policyPath = 'market/host-compatibility.json',
  githubReleases = null,
  requirePayload = false,
}) {
  const root = path.resolve(repoRoot);
  const absStatePath = path.resolve(root, releaseStatePath);
  const absPlanPath = path.resolve(root, planPath);
  const absPolicyPath = path.resolve(root, policyPath);

  if (requireV2Signature || v2SigBytes !== null) {
    try {
      const keysFile = trustedKeysPath ?? path.join(root, 'market/trusted-publishers.json');
      const trustedKeyMap = loadTrustedKeyBuffers(keysFile);
      if (!v2Bytes || !v2SigBytes) {
        throw new Error('Live v2/index.json and detached v2/index.json.sig are required for signature verification');
      }
      verifyDetachedEd25519Signature(v2Bytes, v2SigBytes, trustedKeyMap);
    } catch (err) {
      return {
        status: 'BLOCKED',
        mode: DISPATCH_MODE.BLOCKED,
        plan_id: null,
        plan_sha256: null,
        needs_mcp_build: false,
        publish_targets: [],
        reuse_targets: [],
        blockers: [{ code: 'BLOCK_INVALID_INDEX_SIGNATURE', plugin_id: '*', message: err.message }],
      };
    }
  }

  let parsedV2;
  try {
    parsedV2 = v2Bytes ? JSON.parse(v2Bytes.toString('utf8')) : liveV2Index;
    if (![2, 3].includes(parsedV2?.version) || !Array.isArray(parsedV2.packages)) throw new Error('Expected v2 or v3 market index');
  } catch (err) {
    return {
      status: 'BLOCKED',
      mode: DISPATCH_MODE.BLOCKED,
      plan_id: null,
      plan_sha256: null,
      needs_mcp_build: false,
      publish_targets: [],
      reuse_targets: [],
      blockers: [{ code: 'BLOCK_INVALID_LIVE_INDEX', plugin_id: '*', message: `Malformed live v2 index JSON: ${err.message}` }],
    };
  }

  const inventory = loadWorkspaceInventory(root);
  const trustedKeyIds = new Set(inventory.trustedPublisherKeyIds ?? []);
  const liveBaseline = normalizeBaselineDocument(parsedV2, {
    trustedKeyIds: [...trustedKeyIds],
    sourceLabel: 'live-v2-index',
  });
  const liveShaByTag = buildLiveShaByTag(parsedV2);
  const publishedAssetsByTag = buildPublishedAssetIndex(githubReleases);
  const hostCompatibilityPolicy = existsSync(absPolicyPath)
    ? JSON.parse(readFileSync(absPolicyPath, 'utf8'))
    : null;

  let releaseState;
  try {
    releaseState = loadReleaseState(absStatePath);
  } catch (err) {
    return {
      status: 'BLOCKED',
      mode: DISPATCH_MODE.BLOCKED,
      plan_id: null,
      plan_sha256: null,
      needs_mcp_build: false,
      publish_targets: [],
      reuse_targets: [],
      blockers: [{ code: 'BLOCK_MISSING_RELEASE_STATE', plugin_id: '*', message: err.message }],
    };
  }

  const stateIssues = validateReleaseStateIntegrity({ releaseState, inventory });
  let distribution;
  let desired;
  try {
    assertIndexGeneration(releaseState, parsedV2.version);
    for (const [id, previous] of Object.entries(releaseState.packages)) {
      for (const [version, sha] of Object.entries(previous.version_digests ?? {})) {
        const tag = `${id}@${version}`;
        if (liveShaByTag.has(tag) && liveShaByTag.get(tag) !== sha) {
          stateIssues.push({ code: 'BLOCK_RELEASE_STATE_LIVE_DIGEST_MISMATCH', plugin_id: id,
            message: `Signed archive digest for ${tag} differs from its historical receipt` });
        }
      }
    }
    distribution = indexMarketPolicy(parsedV2.version === 3 ? parsedV2.release_policy : EMPTY_POLICY, releaseState);
    desired = indexMarketPolicy(readMarketPolicy(path.join(root, 'plugins/market-policy.json')), releaseState);
    for (const [tag, entry] of distribution) {
      if ((entry.state !== 'deprecated' && liveShaByTag.has(tag))
        || (entry.state === 'deprecated' && liveShaByTag.get(tag) !== entry.archive_sha256)) {
        throw new Error(`Conflicting signed v3 policy for ${tag}`);
      }
    }
    for (const [tag, entry] of desired) {
      if (liveShaByTag.has(tag) && liveShaByTag.get(tag) !== entry.archive_sha256) {
        throw new Error(`Market policy digest mismatch for ${tag}`);
      }
    }
  } catch (error) {
    stateIssues.push({ code: 'BLOCK_INVALID_MARKET_POLICY', plugin_id: '*', message: error.message });
  }
  const visibleTarget = t => !hiddenRelease(desired, t.plugin_id, t.version);
  if (stateIssues.length > 0) {
    return {
      status: 'BLOCKED',
      mode: DISPATCH_MODE.BLOCKED,
      plan_id: null,
      plan_sha256: null,
      needs_mcp_build: false,
      publish_targets: [],
      reuse_targets: [],
      blockers: stateIssues,
    };
  }

  if (!existsSync(absPlanPath)) {
    const reuseTargets = buildReuseTargetsFromState(releaseState).filter(visibleTarget);
    const { blockers: missingReuse, indexRepairTargets } = verifyReuseTargetsLive(
      reuseTargets,
      liveBaseline,
      publishedAssetsByTag,
      trustedKeyIds,
      { liveShaByTag, releaseState },
    );
    if (missingReuse.length > 0) {
      return {
        status: 'BLOCKED',
        mode: DISPATCH_MODE.BLOCKED,
        plan_id: null,
        plan_sha256: null,
        needs_mcp_build: false,
        publish_targets: [],
        reuse_targets: reuseTargets,
        index_repair_targets: indexRepairTargets,
        blockers: missingReuse,
      };
    }
    return {
      status: 'READY',
      mode: DISPATCH_MODE.INDEX_ONLY_REUSE_PUBLISHED,
      plan_id: null,
      plan_sha256: null,
      needs_mcp_build: false,
      publish_targets: [],
      reuse_targets: reuseTargets,
      index_repair_targets: indexRepairTargets,
      blockers: [],
    };
  }

  let plan;
  try {
    plan = JSON.parse(readFileSync(absPlanPath, 'utf8'));
  } catch (err) {
    return {
      status: 'BLOCKED',
      mode: DISPATCH_MODE.BLOCKED,
      plan_id: null,
      plan_sha256: null,
      needs_mcp_build: false,
      publish_targets: [],
      reuse_targets: [],
      blockers: [{ code: 'PLAN_TAMPERED', plugin_id: '*', message: `Invalid release plan JSON: ${err.message}` }],
    };
  }

  if (plan.schema_version !== 1 || !Array.isArray(plan.items) || computePlanSha256(plan) !== plan.plan_sha256) {
    return {
      status: 'BLOCKED',
      mode: DISPATCH_MODE.BLOCKED,
      plan_id: plan.plan_id ?? null,
      plan_sha256: plan.plan_sha256 ?? null,
      needs_mcp_build: false,
      publish_targets: [],
      reuse_targets: [],
      blockers: [{ code: 'PLAN_TAMPERED', plugin_id: '*', message: 'market/release-plan.json failed schema or plan_sha256 integrity verification' }],
    };
  }

  const plannedPublishItems = plan.items
    .filter((item) => item.action === 'publish')
    .sort((a, b) => a.plugin_id.localeCompare(b.plugin_id));

  // A completed plan may outlive a ledger refresh. Its comparison was made
  // against the former baseline, and legacy plans did not include one. Only
  // skip that pre-publication proof for an entirely index-only operation.
  const unfulfilledPublishItems = plannedPublishItems.filter(({ plugin_id: id, to_version: version }) => {
    const archived = hiddenRelease(distribution, id, version);
    if (archived && archived.archive_sha256 === expectedStateArchiveSha(releaseState, id, version)) return false;
    return !isReleasePublishedInLive(id, version, liveBaseline, publishedAssetsByTag, trustedKeyIds);
  });
  const hiddenTarget = unfulfilledPublishItems.find(item => hiddenRelease(desired, item.plugin_id, item.to_version)
    || hiddenRelease(distribution, item.plugin_id, item.to_version));
  const comparisonIssues = requirePayload && (unfulfilledPublishItems.length || !plannedPublishItems.length)
    ? checkComparisons(plan, releaseState, resolvePluginGraph(root, inventory)) : [];
  if (hiddenTarget || comparisonIssues.length) {
    if (hiddenTarget) comparisonIssues.push({ code: 'BLOCK_HIDDEN_RELEASE', plugin_id: hiddenTarget.plugin_id,
      message: `Cannot publish hidden version ${hiddenTarget.to_version}` });
    return {
      status: 'BLOCKED', mode: DISPATCH_MODE.BLOCKED, plan_id: plan.plan_id, plan_sha256: plan.plan_sha256,
      needs_mcp_build: false, publish_targets: [], reuse_targets: [], blockers: comparisonIssues,
    };
  }

  const fulfilledPublishItems = plannedPublishItems.filter(
    (item) => !unfulfilledPublishItems.some((u) => u.plugin_id === item.plugin_id),
  );

  // If every planned publish item is already live & trusted in BOTH GitHub Releases and live v2,
  // treat the plan as fulfilled and reuse all verified published packages (zero workspace packing).
  if (unfulfilledPublishItems.length === 0) {
    const fulfilledExtras = fulfilledPublishItems.map((item) => ({
      plugin_id: item.plugin_id,
      origin: item.origin,
      version: item.to_version,
      tag: `${item.plugin_id}@${item.to_version}`,
      pkg_file: `${item.plugin_id}-${item.to_version}.agipkg`,
      fulfilled_from_plan: true,
    }));
    const reuseTargets = buildReuseTargetsFromState(releaseState, fulfilledExtras).filter(visibleTarget);
    const { blockers: missingReuse, indexRepairTargets } = verifyReuseTargetsLive(
      reuseTargets,
      liveBaseline,
      publishedAssetsByTag,
      trustedKeyIds,
      { liveShaByTag, releaseState },
    );
    if (missingReuse.length > 0) {
      return {
        status: 'BLOCKED',
        mode: DISPATCH_MODE.BLOCKED,
        plan_id: plan.plan_id,
        plan_sha256: plan.plan_sha256,
        needs_mcp_build: false,
        publish_targets: [],
        reuse_targets: reuseTargets,
        index_repair_targets: indexRepairTargets,
        blockers: missingReuse,
      };
    }
    return {
      status: 'READY',
      mode: DISPATCH_MODE.PLAN_ALREADY_FULFILLED_INDEX_ONLY,
      plan_id: plan.plan_id,
      plan_sha256: plan.plan_sha256,
      needs_mcp_build: false,
      publish_targets: [],
      reuse_targets: reuseTargets,
      index_repair_targets: indexRepairTargets,
      blockers: [],
    };
  }

  // Active unfulfilled Release Plan: fail-closed post-transaction verification + state consistency.
  const verify = verifyReleasePlan({
    repoRoot: root,
    planPath,
    liveBaseline: allocationBaseline(liveBaseline, releaseState, distribution),
    allowAlreadyPublishedSameVersion: true,
    hostCompatibilityPolicy,
  });
  const statePlanIssues = validateReleaseStateAgainstPlan({ releaseState, plan, inventory });
  const blockers = [...verify.issues, ...statePlanIssues];
  // GitHub asset presence can authorize a separate index rebuild, never
  // component selection for a new signed bundle. Retain all plan drift errors.
  if (unfulfilledPublishItems.some((item) => item.plugin_id === AUTOMATIONS)) {
    for (const item of plan.items) {
      if (!COMPONENTS.includes(item.plugin_id) || item.action === 'publish') continue;
      try {
        if (!visibleTarget({ plugin_id: item.plugin_id, version: item.to_version })) {
          throw new Error(`Cannot bundle hidden component ${item.plugin_id}@${item.to_version}`);
        }
        const digest = automationArchiveDigest(parsedV2, item.plugin_id, item.to_version);
        if (githubReleases) {
          const tag = item.plugin_id + '@' + item.to_version;
          const file = item.plugin_id + '-' + item.to_version + '.agipkg';
          const rows = githubReleases.filter(release => release.tag_name === tag && !release.draft);
          const assets = rows.flatMap(row => row.assets ?? []).filter(asset => asset.name === file);
          if (rows.length !== 1 || assets.length !== 1 || assets[0].state !== 'uploaded'
              || (assets[0].digest && assets[0].digest !== 'sha256:' + digest)) {
            throw new Error(`Missing or mismatched GitHub release asset for ${tag}`);
          }
        }
      } catch (err) {
        blockers.push({ code: 'BLOCK_MISSING_PUBLISHED_RELEASE', plugin_id: item.plugin_id, message: err.message });
      }
    }
  }
  if (!verify.valid || blockers.length > 0) {
    return {
      status: 'BLOCKED',
      mode: DISPATCH_MODE.BLOCKED,
      plan_id: plan.plan_id,
      plan_sha256: plan.plan_sha256,
      needs_mcp_build: false,
      publish_targets: [],
      reuse_targets: [],
      blockers,
    };
  }

  const publishTargets = unfulfilledPublishItems.map((item) => {
    const plugin = inventory.byId.get(item.plugin_id);
    const inGh = isReleaseInGithubReleases(item.plugin_id, item.to_version, publishedAssetsByTag);
    return {
      plugin_id: item.plugin_id,
      origin: item.origin,
      version: item.to_version,
      from_version: item.from_version ?? null,
      tag: `${item.plugin_id}@${item.to_version}`,
      pkg_file: `${item.plugin_id}-${item.to_version}.agipkg`,
      dir: plugin?.dir ?? null,
      prerelease: item.prerelease === true,
      // is_mcp is the historical six-platform workflow flag (also used by helpers).
      // Restricted programs compile in the selected Linux package job instead.
      is_mcp: !restrictedMcp(plugin?.manifest) && Boolean(plugin?.mcpPrograms?.length || plugin?.uiCompanionProgram || plugin?.desktopHelperProgram),
      ...(restrictedMcp(plugin?.manifest) ? { restricted_stdio: true } : {}),
      already_in_live_v2: false,
      ...(inGh !== null ? { already_in_github_releases: inGh } : {}),
    };
  });

  const reuseByTag = new Map();
  for (const item of fulfilledPublishItems) {
    const tag = `${item.plugin_id}@${item.to_version}`;
    reuseByTag.set(tag, {
      plugin_id: item.plugin_id,
      origin: item.origin,
      version: item.to_version,
      tag,
      pkg_file: `${item.plugin_id}-${item.to_version}.agipkg`,
      fulfilled_from_plan: true,
    });
  }
  for (const item of plan.items.sort((a, b) => a.plugin_id.localeCompare(b.plugin_id))) {
    const statePkg = releaseState.packages[item.plugin_id];
    if (item.action === 'publish' && item.origin === 'curated' && Array.isArray(statePkg?.exported_versions)) {
      // Preserve frozen historical curated exports alongside the new curated version.
      for (const ver of statePkg.exported_versions) {
        if (ver === item.to_version) continue;
        const tag = `${item.plugin_id}@${ver}`;
        reuseByTag.set(tag, {
          plugin_id: item.plugin_id,
          origin: 'curated',
          version: ver,
          tag,
          pkg_file: `${item.plugin_id}-${ver}.agipkg`,
          curated_frozen_history: true,
        });
      }
      continue;
    }
    if (item.action === 'reuse' || (isDeferred(item) && item.from_version !== null)) {
      const preferred = isDeferred(item) ? item.from_version : item.to_version;
      const retained = availableVersion(statePkg, item.plugin_id, preferred, desired);
      const versions = item.origin === 'curated' && Array.isArray(statePkg?.exported_versions)
        ? [...new Set(statePkg.exported_versions)].sort((a, b) => compareSemver(b, a))
        : [retained].filter(Boolean);
      for (const ver of versions) {
        const tag = `${item.plugin_id}@${ver}`;
        reuseByTag.set(tag, {
          plugin_id: item.plugin_id,
          origin: item.origin,
          version: ver,
          tag,
          pkg_file: `${item.plugin_id}-${ver}.agipkg`,
        });
      }
    }
  }
  const reuseTargets = [...reuseByTag.values()].filter(visibleTarget).sort(
    (a, b) => a.plugin_id.localeCompare(b.plugin_id) || compareSemver(b.version, a.version),
  );

  const { blockers: missingReuse, indexRepairTargets } = verifyReuseTargetsLive(
    reuseTargets,
    liveBaseline,
    publishedAssetsByTag,
    trustedKeyIds,
    { liveShaByTag, releaseState },
  );
  if (missingReuse.length > 0) {
    return {
      status: 'BLOCKED',
      mode: DISPATCH_MODE.BLOCKED,
      plan_id: plan.plan_id,
      plan_sha256: plan.plan_sha256,
      needs_mcp_build: false,
      publish_targets: [],
      reuse_targets: reuseTargets,
      index_repair_targets: indexRepairTargets,
      blockers: missingReuse,
    };
  }

  return {
    status: 'READY',
    mode: DISPATCH_MODE.EXECUTE_RELEASE_PLAN,
    plan_id: plan.plan_id,
    plan_sha256: plan.plan_sha256,
    needs_mcp_build: publishTargets.some((t) => t.is_mcp),
    publish_targets: publishTargets,
    reuse_targets: reuseTargets,
    index_repair_targets: indexRepairTargets,
    blockers: [],
  };
}
