// Run before publishing any release and again before uploading the Pages artifact.
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync, readdirSync } from 'node:fs';
import { dirname, join } from 'node:path';
import { fileURLToPath } from 'node:url';
import { AUTOMATIONS, AUTOMATIONS_CAPABILITY } from './plugin-governance/automation-bundle.mjs';
import { compareSemver, isPrerelease, trySatisfiesRange } from './plugin-governance/semver.mjs';
import { EMPTY_POLICY, fullyRetired, hiddenRelease, indexMarketPolicy, readMarketPolicy } from './plugin-governance/market-policy.mjs';
import { verifyPreviewGraph } from './plugin-governance/candidate-index.mjs';
import { checkCatalogReleases } from './plugin-governance/release-dependencies.mjs';
import { parseToml } from './plugin-governance/toml.mjs';
import {
  baselineSupportsRequirements,
  deriveMinVersionsForPolicy,
} from './plugin-governance/contract-continuity.mjs';

const KEY_ID_RE = /^[a-f0-9]{32}$/;
const SHA256_RE = /^[a-f0-9]{64}$/;

function isPlainObject(value) {
  return Boolean(value) && typeof value === 'object' && !Array.isArray(value);
}

function canonicalJson(value) {
  if (Array.isArray(value)) return `[${value.map(canonicalJson).join(',')}]`;
  if (isPlainObject(value)) {
    const keys = Object.keys(value).sort();
    return `{${keys.map(k => `${JSON.stringify(k)}:${canonicalJson(value[k])}`).join(',')}}`;
  }
  return JSON.stringify(value);
}

export function checkSigningKeys(env) {
  if (env.PUBLISH === 'false') return;
  if (env.PUBLISH !== 'true') throw new Error('Expected an explicit PUBLISH mode');
  if (env.HAS_PACKAGE_KEY !== 'true') throw new Error('Official releases require PLUGIN_SIGNING_KEY_B64');
  if (env.HAS_INDEX_KEY !== 'true') throw new Error('Official indexes require MARKET_SIGNING_KEY_B64');
}

export function officialPlugins(plugins) {
  const sources = readdirSync(plugins).filter(name => name.startsWith('agistack.')).sort();
  if (!sources.length) throw new Error('No official plugin sources found');
  return sources.map(name => {
    const path = join(plugins, name, 'agistack-plugin.toml');
    const { id, version } = parseToml(readFileSync(path, 'utf8'));
    if (id !== name || typeof version !== 'string' || !version) throw new Error(`Invalid identity in ${path}`);
    return { id, version };
  });
}

export function publishedOfficialPlugins(
  plugins,
  releaseStatePath = null,
  releasePlanPath = null,
  policyPath = null,
  marketPolicy = EMPTY_POLICY,
) {
  if (releaseStatePath && existsSync(releaseStatePath)) {
    const state = JSON.parse(readFileSync(releaseStatePath, 'utf8'));
    if (!isPlainObject(state) || state.schema_version !== 1 || !isPlainObject(state.packages)) {
      throw new Error(`Invalid release state at ${releaseStatePath}: expected schema_version 1`);
    }
    const distribution = indexMarketPolicy(marketPolicy, state);
    const policy = policyPath && existsSync(policyPath)
      ? loadCompatibilityPolicy(policyPath)
      : null;
    const retiredByPolicy = policy?.retired_packages ?? {};
    const workspaceById = new Map(officialPlugins(plugins).map(item => [item.id, item]));
    const byId = new Map();
    for (const id of Object.keys(state.packages).sort()) {
      const entry = state.packages[id];
      if (!isPlainObject(entry) || entry.kind !== 'official') continue;
      if (fullyRetired(distribution, id, entry)) continue;
      const isRetired = entry.status === 'retired' || Object.prototype.hasOwnProperty.call(retiredByPolicy, id);
      if (!workspaceById.has(id) && !isRetired) {
        throw new Error(`Published plugin '${id}' in ${releaseStatePath} is missing from ${plugins}`);
      }
      const version = entry.latest_stable_version ?? entry.latest_prerelease_version;
      if (typeof version !== 'string' || !version) {
        throw new Error(`Published plugin '${id}' in ${releaseStatePath} has no active version`);
      }
      byId.set(id, version);
    }
    if (releasePlanPath && existsSync(releasePlanPath)) {
      const plan = JSON.parse(readFileSync(releasePlanPath, 'utf8'));
      if (!isPlainObject(plan) || plan.schema_version !== 1 || !Array.isArray(plan.items)) {
        throw new Error(`Invalid release plan at ${releasePlanPath}: expected schema_version 1`);
      }
      for (const item of plan.items) {
        if (item?.action !== 'publish' || item?.origin !== 'official') continue;
        if (!workspaceById.has(item.plugin_id)) {
          throw new Error(`Planned plugin '${item.plugin_id}' in ${releasePlanPath} is missing from ${plugins}`);
        }
        if (typeof item.to_version !== 'string' || !item.to_version) {
          throw new Error(`Planned plugin '${item.plugin_id}' in ${releasePlanPath} has invalid to_version`);
        }
        byId.set(item.plugin_id, item.to_version);
      }
    }
    const published = [...byId.entries()]
      .sort(([a], [b]) => a.localeCompare(b))
      .map(([id, version]) => ({ id, version }));
    if (!published.length && !distribution.size) throw new Error(`No published official plugins found in ${releaseStatePath}`);
    return published;
  }
  return officialPlugins(plugins);
}

export function loadCompatibilityPolicy(policyPath) {
  const raw = JSON.parse(readFileSync(policyPath, 'utf8'));
  if (!isPlainObject(raw) || raw.schema_version !== 1) {
    throw new Error(`Invalid compatibility policy ${policyPath}: expected schema_version 1`);
  }
  if (!Array.isArray(raw.host_releases)) {
    throw new Error(`Invalid compatibility policy ${policyPath}: host_releases must be an array`);
  }
  for (const field of [
    'legacy_v1_caps',
    'legacy_v1_allowed_versions',
    'legacy_v1_upgrade_notes',
    'package_overrides',
    'retired_packages',
  ]) {
    if (raw[field] !== undefined && !isPlainObject(raw[field])) {
      throw new Error(`Invalid compatibility policy ${policyPath}: ${field} must be an object`);
    }
  }
  if (raw.legacy_v1_excluded !== undefined) {
    if (!Array.isArray(raw.legacy_v1_excluded) || raw.legacy_v1_excluded.some((id) => typeof id !== 'string' || !id.trim())) {
      throw new Error(`Invalid compatibility policy ${policyPath}: legacy_v1_excluded must be an array of non-empty strings`);
    }
  }
  return {
    schema_version: 1,
    host_releases: raw.host_releases,
    legacy_v1_caps: raw.legacy_v1_caps ?? {},
    legacy_v1_excluded: raw.legacy_v1_excluded ?? [],
    legacy_v1_allowed_versions: raw.legacy_v1_allowed_versions ?? {},
    legacy_v1_upgrade_notes: raw.legacy_v1_upgrade_notes ?? {},
    package_overrides: raw.package_overrides ?? {},
    retired_packages: raw.retired_packages ?? {},
  };
}

function validateVersionAsset(id, asset, label) {
  if (!isPlainObject(asset) || typeof asset.version !== 'string' || !asset.version) {
    throw new Error(`${label}: ${id} contains malformed version entry`);
  }
  if (!KEY_ID_RE.test(asset.signer_key_id ?? '')) {
    throw new Error(`${label}: ${id}@${asset.version} has invalid signer_key_id`);
  }
  if (!SHA256_RE.test(asset.sha256 ?? '')) {
    throw new Error(`${label}: ${id}@${asset.version} has invalid sha256`);
  }
  if (typeof asset.download_url !== 'string' || !asset.download_url.startsWith('https://')
      || !asset.download_url.endsWith(`/${id}-${asset.version}.agipkg`)) {
    throw new Error(`${label}: ${id}@${asset.version} has invalid download_url`);
  }
}

function indexPackagesById(doc, label, allowEmpty = false) {
  if (!Array.isArray(doc?.packages) || (!allowEmpty && doc.packages.length === 0)) {
    throw new Error(`${label}: packages array is missing or empty`);
  }
  const byId = new Map();
  for (const pkg of doc.packages) {
    if (!isPlainObject(pkg) || typeof pkg.id !== 'string' || !pkg.id) {
      throw new Error(`${label}: package entry is missing valid id`);
    }
    if (byId.has(pkg.id)) {
      throw new Error(`${label}: duplicate package id ${pkg.id}`);
    }
    if (!Array.isArray(pkg.versions) || pkg.versions.length === 0) {
      throw new Error(`${label}: ${pkg.id} has no versions`);
    }
    const verMap = new Map();
    for (const asset of pkg.versions) {
      validateVersionAsset(pkg.id, asset, label);
      if (verMap.has(asset.version)) {
        throw new Error(`${label}: duplicate version ${pkg.id}@${asset.version}`);
      }
      verMap.set(asset.version, asset);
    }
    byId.set(pkg.id, { entry: pkg, verMap });
  }
  return byId;
}

export function checkVersions(index, releases) {
  const failures = [];
  for (const { id, version } of releases) {
    const entries = index.packages.filter(pkg => pkg.id === id);
    const [entry] = entries;
    const versions = entry?.versions?.filter(item => item.version === version) ?? [];
    const [asset] = versions;
    // The market deliberately prefers the latest stable version over prereleases.
    if (entries.length !== 1 || (!version.includes('-') && entry.version !== version)
        || versions.length !== 1 || !KEY_ID_RE.test(asset.signer_key_id)
        || !SHA256_RE.test(asset.sha256) || !asset.download_url?.startsWith('https://')
        || !asset.download_url.endsWith(`/${id}-${version}.agipkg`)) {
      failures.push(`${id}@${version}`);
    }
  }
  if (failures.length) throw new Error(`Missing or conflicting signed releases in market index: ${failures.join(', ')}`);
}

function checkAtomicDualParity(v1, v2, policy) {
  if (!isPlainObject(v1) || v1.version !== 1) {
    throw new Error(`Legacy v1 index must declare version=1 (got ${String(v1?.version)})`);
  }
  if (!isPlainObject(v2) || v2.version !== 2 || v2.schema_version !== 2) {
    throw new Error(`Contract-Aware v2 index must declare version=2 and schema_version=2 (got version=${String(v2?.version)}, schema_version=${String(v2?.schema_version)})`);
  }
  if (typeof v1.generated_at !== 'string' || !v1.generated_at || v1.generated_at !== v2.generated_at) {
    throw new Error(`Atomic dual-index generated_at mismatch: v1=${String(v1.generated_at)} vs v2=${String(v2.generated_at)}`);
  }
  if (typeof v1.title !== 'string' || !v1.title || v1.title !== v2.title) {
    throw new Error(`Atomic dual-index title mismatch: v1=${String(v1.title)} vs v2=${String(v2.title)}`);
  }
  if (!Array.isArray(v2.host_releases) || canonicalJson(v2.host_releases) !== canonicalJson(policy.host_releases)) {
    throw new Error('v2 host_releases does not match checked-in market/host-compatibility.json');
  }
  for (const rel of v2.host_releases) {
    if (!isPlainObject(rel) || typeof rel.id !== 'string' || !rel.id) {
      throw new Error('v2 host_releases contains malformed entry');
    }
    const hostPre = typeof rel.host_version === 'string' && isPrerelease(rel.host_version);
    const clientPre = typeof rel.client_version === 'string' && isPrerelease(rel.client_version);
    if (rel.channel !== 'stable' || hostPre || clientPre) {
      throw new Error(`v2 host_releases entry '${rel.id}' must be a real stable release (got channel='${String(rel.channel)}', host='${String(rel.host_version)}', client='${String(rel.client_version)}')`);
    }
  }
}

function checkPolicyCappedPackage(id, cap, v1Rec, v2Rec, policy, stableClientVersions, distribution) {
  const { entry: v1Entry, verMap: v1Vers } = v1Rec;
  const { entry: v2Entry, verMap: v2Vers } = v2Rec;

  if (v1Entry.version !== cap) {
    throw new Error(`Legacy v1 top-level version for ${id} must be capped at ${cap} (got ${v1Entry.version})`);
  }
  if (!v1Vers.has(cap)) {
    throw new Error(`Legacy v1 versions[] for ${id} must include cap version ${cap}`);
  }
  for (const ver of v1Vers.keys()) {
    if (compareSemver(ver, cap) > 0) {
      throw new Error(`Legacy v1 versions[] for ${id} leaked newer version ${ver} above cap ${cap}`);
    }
  }

  const allowed = policy.legacy_v1_allowed_versions[id];
  if (Array.isArray(allowed)) {
    const expected = [...new Set(allowed)].filter(ver => !hiddenRelease(distribution, id, ver))
      .sort((a, b) => compareSemver(b, a));
    const actual = v1Entry.versions.map(v => v.version);
    if (canonicalJson(actual) !== canonicalJson(expected)) {
      throw new Error(`Legacy v1 versions[] for ${id} must match allowlist ${JSON.stringify(expected)} (got ${JSON.stringify(actual)})`);
    }
  }

  const hasNewerInV2 = [...v2Vers.keys()].some(ver => compareSemver(ver, cap) > 0);
  const notes = policy.legacy_v1_upgrade_notes[id];
  if (hasNewerInV2 && isPlainObject(notes)) {
    const enNote = typeof notes.en === 'string' ? notes.en.trim() : '';
    if (enNote && !String(v1Entry.description ?? '').includes(enNote)) {
      throw new Error(`Legacy v1 description for ${id} is missing configured upgrade note`);
    }
    if (enNote && String(v2Entry.description ?? '').includes(enNote)) {
      throw new Error(`v2 description for ${id} must not include legacy v1 upgrade note`);
    }
    // Collect unreleased min_client_version targets referenced by overrides for this plugin.
    const unreleasedTargets = new Set();
    for (const [key, ov] of Object.entries(policy.package_overrides)) {
      if (!key.startsWith(`${id}@`) || !isPlainObject(ov)) continue;
      if (typeof ov.min_client_version === 'string' && !stableClientVersions.has(ov.min_client_version)) {
        unreleasedTargets.add(ov.min_client_version);
      }
    }
    for (const [lang, rawNote] of Object.entries(notes)) {
      const note = typeof rawNote === 'string' ? rawNote.trim() : '';
      if (!note) continue;
      for (const unreleased of unreleasedTargets) {
        if (note.includes(unreleased)) {
          throw new Error(`Legacy v1 upgrade note for ${id} (${lang}) promises unreleased client version ${unreleased}`);
        }
      }
      const v1LocaleDesc = String(v1Entry.locales?.[lang]?.description ?? '');
      if (!v1LocaleDesc.includes(note)) {
        throw new Error(`Legacy v1 locale '${lang}' description for ${id} is missing configured upgrade note`);
      }
      const v2LocaleDesc = String(v2Entry.locales?.[lang]?.description ?? '');
      if (v2LocaleDesc.includes(note)) {
        throw new Error(`v2 locale '${lang}' description for ${id} must not include legacy v1 upgrade note`);
      }
    }
  }
}

function checkV2ContractOverrides(v2ById, policy) {
  const knownHostReleaseIds = new Set(policy.host_releases.map(r => r.id));
  for (const [key, ov] of Object.entries(policy.package_overrides)) {
    const at = key.indexOf('@');
    if (at <= 0 || !isPlainObject(ov)) {
      throw new Error(`Invalid compatibility policy override '${key}'`);
    }
    const ver = key.slice(at + 1);
    const verifiedList = Array.isArray(ov.verified_baselines)
      ? ov.verified_baselines.filter(b => typeof b === 'string' && b.trim())
      : [];
    const expectedSha = typeof ov.expected_sha256 === 'string' && ov.expected_sha256.trim()
      ? ov.expected_sha256.trim()
      : null;
    if (ver === '*') {
      if (verifiedList.length > 0) {
        throw new Error(`Wildcard policy override '${key}' must not declare verified_baselines`);
      }
      if (expectedSha !== null) {
        throw new Error(`Wildcard policy override '${key}' must not declare expected_sha256`);
      }
      continue;
    }
    if (expectedSha !== null && !SHA256_RE.test(expectedSha.toLowerCase())) {
      throw new Error(`Policy override '${key}' has invalid expected_sha256 '${expectedSha}'`);
    }
    if (verifiedList.length > 0 && expectedSha === null) {
      throw new Error(`Policy override '${key}' declares verified_baselines without pinning immutable expected_sha256`);
    }
    for (const baselineId of verifiedList) {
      if (!knownHostReleaseIds.has(baselineId.trim())) {
        throw new Error(`Policy override '${key}' references unknown baseline '${baselineId}' not in host_releases`);
      }
    }
  }

  for (const [id, v2Rec] of v2ById) {
    for (const [ver, asset] of v2Rec.verMap) {
      const emittedVerified = Array.isArray(asset.contracts?.verified_baselines)
        ? asset.contracts.verified_baselines
        : [];
      for (const baselineId of emittedVerified) {
        if (!knownHostReleaseIds.has(baselineId)) {
          throw new Error(`v2 package ${id}@${ver} references unknown baseline '${baselineId}' not in host_releases`);
        }
      }
      if (emittedVerified.length > 0) {
        const exactOv = policy.package_overrides[`${id}@${ver}`];
        const expectedSha = typeof exactOv?.expected_sha256 === 'string'
          ? exactOv.expected_sha256.trim().toLowerCase()
          : '';
        if (!exactOv || !expectedSha || asset.sha256.toLowerCase() !== expectedSha) {
          throw new Error(
            `v2 package ${id}@${ver} emits verified_baselines without a digest-pinned exact policy override matching sha256 ${asset.sha256}`,
          );
        }
        const approvedSet = new Set(
          Array.isArray(exactOv.verified_baselines)
            ? exactOv.verified_baselines.map(b => String(b).trim()).filter(Boolean)
            : [],
        );
        for (const baselineId of emittedVerified) {
          if (!approvedSet.has(baselineId)) {
            throw new Error(
              `v2 package ${id}@${ver} emits unapproved verified_baselines entry '${baselineId}' not pinned in exact policy override`,
            );
          }
        }
      }
    }
  }
  for (const [key, ov] of Object.entries(policy.package_overrides)) {
    const at = key.indexOf('@');
    if (at <= 0) continue;
    const id = key.slice(0, at);
    const ver = key.slice(at + 1);
    if (ver === '*') continue;
    const v2Rec = v2ById.get(id);
    if (!v2Rec || !v2Rec.verMap.has(ver)) continue;
    const asset = v2Rec.verMap.get(ver);
    if (!isPlainObject(asset.contracts)) {
      throw new Error(`v2 package ${id}@${ver} is missing required contracts metadata`);
    }
    if (typeof ov.expected_sha256 === 'string' && ov.expected_sha256.trim()) {
      const expected = ov.expected_sha256.trim().toLowerCase();
      if (asset.sha256.toLowerCase() !== expected) {
        throw new Error(`v2 package ${id}@${ver} sha256 mismatch (expected ${expected}, got ${asset.sha256})`);
      }
    }
    for (const [svc, range] of Object.entries(ov.service_contracts ?? {})) {
      if (asset.contracts.service_contracts?.[svc] !== range) {
        throw new Error(`v2 package ${id}@${ver} contracts.service_contracts.${svc} expected '${range}'`);
      }
    }
    if (ov.min_host_version && asset.contracts.min_host_version !== ov.min_host_version) {
      throw new Error(`v2 package ${id}@${ver} contracts.min_host_version expected '${ov.min_host_version}'`);
    }
    if (ov.min_client_version && asset.contracts.min_client_version !== ov.min_client_version) {
      throw new Error(`v2 package ${id}@${ver} contracts.min_client_version expected '${ov.min_client_version}'`);
    }
    for (const baselineId of ov.verified_baselines ?? []) {
      if (!knownHostReleaseIds.has(baselineId)) {
        throw new Error(`Policy override ${id}@${ver} references unknown baseline '${baselineId}'`);
      }
      if (!Array.isArray(asset.contracts.verified_baselines) || !asset.contracts.verified_baselines.includes(baselineId)) {
        throw new Error(`v2 package ${id}@${ver} contracts.verified_baselines missing '${baselineId}'`);
      }
    }
  }
}

function checkV2ContractContinuity(v2ById, policy) {
  const hostReleases = Array.isArray(policy.host_releases) ? policy.host_releases : [];
  const baselineById = new Map(hostReleases.filter((r) => r?.id).map((r) => [r.id, r]));
  for (const [id, v2Rec] of v2ById) {
    const sorted = [...v2Rec.verMap.entries()].sort(([a], [b]) => compareSemver(a, b));
    let prev = null;
    for (const [ver, asset] of sorted) {
      const contracts = isPlainObject(asset.contracts) ? asset.contracts : {};
      const sc = isPlainObject(contracts.service_contracts) ? contracts.service_contracts : {};
      const sfp = isPlainObject(contracts.service_fingerprints) ? contracts.service_fingerprints : {};
      const verified = Array.isArray(contracts.verified_baselines) ? contracts.verified_baselines : [];
      const channel = isPrerelease(ver) ? 'beta' : 'stable';
      const derived = deriveMinVersionsForPolicy({
        hostApi: contracts.host_api ?? asset.engine_range ?? null,
        schemaVersion: contracts.schema_version ?? null,
        requiredCapabilities: contracts.required_capabilities ?? [],
        serviceContracts: sc,
        serviceNames: Object.keys(sfp),
        verifiedBaselines: verified,
      }, hostReleases, channel);
      const explicitMinHost = typeof contracts.min_host_version === 'string' && contracts.min_host_version.trim()
        ? contracts.min_host_version.trim()
        : null;
      const explicitMinClient = typeof contracts.min_client_version === 'string' && contracts.min_client_version.trim()
        ? contracts.min_client_version.trim()
        : null;
      const effMinHost = explicitMinHost ?? derived.minHostVersion;
      const effMinClient = explicitMinClient ?? derived.minClientVersion;
      const firstFp = Object.values(sfp).find((v) => typeof v === 'string' && v.startsWith('sha256:')) ?? null;

      if (prev) {
        for (const [svc, prevRange] of Object.entries(prev.sc)) {
          if (!sc[svc] && Object.prototype.hasOwnProperty.call(sfp, svc)) {
            throw new Error(
              `v2 package ${id}@${ver} continuity error: dropped inherited service_contracts.${svc} ('${prevRange}') from ${prev.ver}`,
            );
          }
        }
        const sameFp = Object.keys(sfp).length > 0 && prev.firstFp && prev.firstFp === firstFp;
        for (const [field, relField, prevMin, effMin] of [
          ['min_host_version', 'host_version', prev.minHost, effMinHost],
          ['min_client_version', 'client_version', prev.minClient, effMinClient],
        ]) {
          if (!prevMin) continue;
          if (!effMin) {
            throw new Error(
              `v2 package ${id}@${ver} continuity error: missing inherited ${field} ('${prevMin}') from ${prev.ver}`,
            );
          }
          if (compareSemver(effMin, prevMin) < 0) {
            const hasEvidence = !sameFp && verified.some((bid) => {
              const rel = baselineById.get(bid);
              if (!rel || typeof rel[relField] !== 'string') return false;
              return compareSemver(rel[relField], effMin) <= 0 && compareSemver(rel[relField], prevMin) < 0;
            });
            if (!hasEvidence) {
              throw new Error(
                `v2 package ${id}@${ver} continuity error: lowered ${field} from '${prevMin}' to '${effMin}' without trusted verified_baselines evidence`,
              );
            }
          }
        }
      }

      prev = {
        ver,
        sc,
        minHost: explicitMinHost ?? (prev?.minHost ? effMinHost : null),
        minClient: explicitMinClient ?? (prev?.minClient ? effMinClient : null),
        firstFp,
      };
    }
  }
}

function checkV3Publication(v3, v2, v2ById, policy, marketPolicy, distribution) {
  if (v3.version !== 3 || v3.schema_version !== 3 || v3.generated_at !== v2.generated_at
      || v3.title !== v2.title || canonicalJson(v3.host_releases) !== canonicalJson(v2.host_releases)
      || canonicalJson(v3.release_policy) !== canonicalJson(marketPolicy)) {
    throw new Error('Atomic v3 publication or release_policy mismatch');
  }
  const v3ById = indexPackagesById(v3, 'Policy-aware v3', distribution.size > 0);
  for (const [id, { verMap }] of v2ById) {
    for (const [version, asset] of verMap) {
      if (canonicalJson(asset) !== canonicalJson(v3ById.get(id)?.verMap.get(version))) {
        throw new Error(`Asset metadata mismatch between v2 and v3 for ${id}@${version}`);
      }
    }
  }
  for (const [id, { entry, verMap }] of v3ById) {
    if (!verMap.has(entry.version)) throw new Error(`Missing v3 top-level release for ${id}`);
    for (const [version, asset] of verMap) {
      if (hiddenRelease(distribution, id, version)) throw new Error(`Hidden release in index: ${id}@${version}`);
      const inV2 = v2ById.get(id)?.verMap.has(version) ?? false;
      const v3Only = asset.contracts?.schema_version === '3.0' || asset.schema_version === '3.0';
      if (inV2 === v3Only || (v3Only && asset.delivery?.abi_major !== 3)) {
        throw new Error(`Schema projection mismatch for ${id}@${version} in v2/v3`);
      }
    }
  }
  for (const [tag, entry] of distribution) {
    if (entry.state === 'deprecated'
        && v3ById.get(entry.plugin_id)?.verMap.get(entry.version)?.sha256 !== entry.archive_sha256) {
      throw new Error(`Missing or conflicting deprecated archive for ${tag}`);
    }
  }
  checkV2ContractOverrides(v3ById, policy);
  checkV2ContractContinuity(v3ById, policy);
}

export function checkDualIndexPublication({
  v1, v2, v3 = null, policy, releases = null, marketPolicy = EMPTY_POLICY, releaseState = null,
}) {
  checkAtomicDualParity(v1, v2, policy);
  const distribution = indexMarketPolicy(marketPolicy);
  if (!v3 && distribution.size) throw new Error('Market policy requires v3');
  const v1ById = indexPackagesById(v1, 'Legacy v1', Boolean(v3));
  const v2ById = indexPackagesById(v2, 'Contract-Aware v2', Boolean(v3));
  if (v3) checkV3Publication(v3, v2, v2ById, policy, marketPolicy, distribution);

  const excludedSet = new Set(Array.isArray(policy.legacy_v1_excluded) ? policy.legacy_v1_excluded : []);
  for (const id of excludedSet) {
    if (Object.prototype.hasOwnProperty.call(policy.legacy_v1_caps, id)) {
      throw new Error(`Policy conflict: ${id} cannot appear in both legacy_v1_caps and legacy_v1_excluded`);
    }
    if (v1ById.has(id)) {
      throw new Error(`Legacy v1 leaked excluded package ${id}`);
    }
  }

  const v1Ids = [...v1ById.keys()].sort();
  if (v1ById.has(AUTOMATIONS)) throw new Error('Legacy v1 cannot expose automation envelopes');
  for (const asset of v2ById.get(AUTOMATIONS)?.verMap.values() ?? []) {
    const required = asset.contracts?.required_capabilities;
    if (!Array.isArray(required) || !required.includes(AUTOMATIONS_CAPABILITY)) {
      throw new Error('Automation release is missing its required host capability');
    }
  }
  // Match index-gen: a hidden cap removes the entire v1 entry. Never
  // promote another release to a frozen client without verification.
  const hiddenCap = id => hiddenRelease(distribution, id, policy.legacy_v1_caps[id]);
  const expectedV1Ids = [...v2ById.keys()].filter(id => !excludedSet.has(id) && !hiddenCap(id)).sort();
  if (canonicalJson(v1Ids) !== canonicalJson(expectedV1Ids)) {
    throw new Error(`Dual-index package set mismatch between v1 (${v1Ids.length}) and expected v2 minus excluded (${expectedV1Ids.length})`);
  }

  for (const [id, v1Rec] of v1ById) {
    const v2Rec = v2ById.get(id);
    for (const [ver, v1Asset] of v1Rec.verMap) {
      const v2Asset = v2Rec.verMap.get(ver);
      if (!v2Asset) {
        throw new Error(`Legacy v1 contains ${id}@${ver} absent from v2 index`);
      }
      if (v1Asset.sha256 !== v2Asset.sha256
          || v1Asset.signer_key_id !== v2Asset.signer_key_id
          || v1Asset.download_url !== v2Asset.download_url) {
        throw new Error(`Asset metadata mismatch between v1 and v2 for ${id}@${ver}`);
      }
    }
  }

  const stableClientVersions = new Set(
    policy.host_releases.filter(r => r.channel === 'stable').map(r => r.client_version),
  );

  for (const [id, cap] of Object.entries(policy.legacy_v1_caps)) {
    if (hiddenCap(id)) continue;
    if (!v1ById.has(id) || !v2ById.has(id)) {
      throw new Error(`Policy legacy_v1_caps references missing package ${id}`);
    }
    checkPolicyCappedPackage(id, cap, v1ById.get(id), v2ById.get(id), policy, stableClientVersions, distribution);
  }

  for (const [id, v1Rec] of v1ById) {
    if (Object.prototype.hasOwnProperty.call(policy.legacy_v1_caps, id)) continue;
    const v2Rec = v2ById.get(id);
    if (v1Rec.entry.version !== v2Rec.entry.version) {
      throw new Error(`Uncapped package ${id} version mismatch: v1=${v1Rec.entry.version} vs v2=${v2Rec.entry.version}`);
    }
    const v1VerList = v1Rec.entry.versions.map(v => v.version);
    const v2VerList = v2Rec.entry.versions.map(v => v.version);
    if (canonicalJson(v1VerList) !== canonicalJson(v2VerList)) {
      throw new Error(`Uncapped package ${id} versions[] mismatch between v1 and v2`);
    }
  }

  checkV2ContractOverrides(v2ById, policy);
  checkV2ContractContinuity(v2ById, policy);

  // Every version exposed in Legacy v1 whose host_api matches shipped desktop-0.2.0
  // MUST also satisfy desktop-0.2.0's schema, capabilities (e.g. blocking activation:on_tool),
  // and service_contracts (e.g. blocking bot@^2.1.0), so 0.2.0 clients are never misled
  // into installing a package that passes host_api yet fails at runtime.
  const legacyBaseline = policy.host_releases.find(r => r.id === 'desktop-0.2.0');
  if (legacyBaseline) {
    for (const [id, v1Rec] of v1ById) {
      const v2Rec = v2ById.get(id);
      for (const [ver, v1Asset] of v1Rec.verMap) {
        const contracts = v1Asset.contracts ?? v2Rec?.verMap.get(ver)?.contracts ?? null;
        if (!contracts) continue;
        const hostApi = contracts.host_api ?? v1Asset.engine_range ?? null;
        const matchesLegacyHostApi = !hostApi
          || trySatisfiesRange(legacyBaseline.host_api ?? '0.2.0', hostApi).matched;
        if (!matchesLegacyHostApi) continue;
        const ok = baselineSupportsRequirements(legacyBaseline, {
          hostApi,
          schemaVersion: contracts.schema_version ?? null,
          requiredCapabilities: contracts.required_capabilities ?? [],
          serviceContracts: contracts.service_contracts ?? {},
        });
        if (!ok) {
          throw new Error(
            `Legacy v1 exposes ${id}@${ver}, which matches ${legacyBaseline.id} host_api '${String(hostApi ?? '*')}' yet is incompatible with ${legacyBaseline.id} (capabilities=${JSON.stringify(contracts.required_capabilities ?? [])}, service_contracts=${JSON.stringify(contracts.service_contracts ?? {})})`,
          );
        }
      }
    }
  }

  if (Array.isArray(releases)) {
    const visible = releases.filter(({ id, version }) => !hiddenRelease(distribution, id, version));
    if (v3) {
      checkVersions(v3, visible);
      // An emergency withdrawal must still be publishable. Check new
      // releases against the actual signed assets, even on a retry.
      const added = visible.filter(({ id, version }) => !releaseState?.packages[id]?.exported_versions?.includes(version));
      checkCatalogReleases(v3, added, releaseState);
    }
    const legacy = v3 ? visible.filter(({ id, version }) => v2ById.get(id)?.verMap.has(version)) : visible;
    checkVersions(v2, legacy);
    // v1 MUST publish every uncapped workspace official plugin at its current stable version.
    const uncappedReleases = legacy.filter(
      ({ id }) => !Object.prototype.hasOwnProperty.call(policy.legacy_v1_caps, id) && !excludedSet.has(id),
    );
    checkVersions(v1, uncappedReleases);
  }
}

function readDetachedSignature(indexPath) {
  const sigPath = `${indexPath}.sig`;
  if (!existsSync(sigPath)) {
    throw new Error(`Missing detached index signature: ${sigPath}`);
  }
  const sig = JSON.parse(readFileSync(sigPath, 'utf8'));
  if (!isPlainObject(sig) || !KEY_ID_RE.test(sig.key_id ?? '')
      || typeof sig.signature !== 'string' || !sig.signature) {
    throw new Error(`Malformed detached index signature: ${sigPath}`);
  }
  return sig;
}

export function verifyDualIndexPublication({
  host,
  index,
  v2Index,
  v3Index = null,
  marketPolicyPath = null,
  policy: policyPath,
  keys,
  plugins,
  releaseState = null,
  releasePlan = null,
  requireSignatures = true,
  requireWorkspaceReleases = true,
}) {
  if (!existsSync(index)) throw new Error(`Missing Legacy v1 index: ${index}`);
  if (!existsSync(v2Index)) throw new Error(`Missing Contract-Aware v2 index: ${v2Index}`);

  const verifyArgs = target => (requireSignatures
    ? ['plugin', 'index-verify', target, '--trusted-keys', keys]
    : ['plugin', 'index-verify', target]);

  execFileSync(host, verifyArgs(index), { stdio: 'pipe' });
  execFileSync(host, verifyArgs(v2Index), { stdio: 'pipe' });

  if (v3Index) execFileSync(host, verifyArgs(v3Index), { stdio: 'pipe' });

  if (requireSignatures) {
    const v1Sig = readDetachedSignature(index);
    const v2Sig = readDetachedSignature(v2Index);
    if (v3Index && readDetachedSignature(v3Index).key_id !== v2Sig.key_id) throw new Error('v3 signer mismatch');
    if (v1Sig.key_id !== v2Sig.key_id) {
      throw new Error(`Dual-index signer mismatch: v1=${v1Sig.key_id} vs v2=${v2Sig.key_id}`);
    }
  }

  const v1 = JSON.parse(readFileSync(index, 'utf8'));
  const v2 = JSON.parse(readFileSync(v2Index, 'utf8'));
  const v3 = v3Index ? JSON.parse(readFileSync(v3Index, 'utf8')) : null;
  const marketPolicy = readMarketPolicy(marketPolicyPath);
  for (const [doc, baseDir, label] of [
    [v1, dirname(index), 'Legacy v1'],
    [v2, dirname(v2Index), 'Contract-Aware v2'],
    ...(v3 ? [[v3, dirname(v3Index), 'Policy-aware v3']] : []),
  ]) {
    for (const pkg of doc.packages ?? []) {
      if (typeof pkg.icon === 'string' && pkg.icon.startsWith('icons/')) {
        const iconFile = join(baseDir, pkg.icon);
        if (!existsSync(iconFile)) {
          throw new Error(`${label}: missing icon asset '${pkg.icon}' for ${pkg.id}`);
        }
      }
    }
  }
  const policy = loadCompatibilityPolicy(policyPath);
  const releases = requireWorkspaceReleases ? publishedOfficialPlugins(plugins, releaseState, releasePlan, policyPath, marketPolicy) : null;
  const ledger = releaseState && existsSync(releaseState) ? JSON.parse(readFileSync(releaseState, 'utf8')) : null;
  checkDualIndexPublication({ v1, v2, v3, policy, releases, marketPolicy, releaseState: ledger });
}

export function verifyPublication(options) {
  if (options.v2Index || options.policy) {
    verifyDualIndexPublication({
      ...options,
      requireSignatures: true,
      requireWorkspaceReleases: true,
    });
    return;
  }
  execFileSync(options.host, ['plugin', 'index-verify', options.index, '--trusted-keys', options.keys], { stdio: 'pipe' });
  checkVersions(
    JSON.parse(readFileSync(options.index, 'utf8')),
    publishedOfficialPlugins(options.plugins, options.releaseState ?? null, options.releasePlan ?? null, options.policy ?? null),
  );
}

export function verifyPreviewPublication(options) {
  verifyDualIndexPublication({
    ...options,
    requireSignatures: false,
    requireWorkspaceReleases: false,
  });
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  switch (process.argv[2]) {
    case 'keys':
      checkSigningKeys(process.env);
      break;
    case 'verify':
      verifyPublication({
        host: './target/debug/agistack-plugin',
        index: 'site/index.json',
        v2Index: 'site/v2/index.json',
        v3Index: 'site/v3/index.json',
        marketPolicyPath: 'plugins/market-policy.json',
        policy: 'market/host-compatibility.json',
        keys: 'market/trusted-publishers.json',
        plugins: 'plugins',
        releaseState: existsSync('market/release-state.json') ? 'market/release-state.json' : null,
        releasePlan: existsSync('market/release-plan.json') ? 'market/release-plan.json' : null,
      });
      break;
    case 'verify-preview': {
      verifyPreviewPublication({
        host: './target/debug/agistack-plugin',
        index: 'site/index.json',
        v2Index: 'site/v2/index.json',
        v3Index: 'site/v3/index.json',
        marketPolicyPath: 'plugins/market-policy.json',
        policy: 'market/host-compatibility.json',
        plugins: 'plugins',
      });
      if (process.argv[3] || existsSync('market/release-plan.json')) {
        if (!process.argv[3] || !process.argv[4]) throw new Error('Release previews require a dispatch and packed candidates');
        verifyPreviewGraph({
          dispatch: process.argv[3], dist: process.argv[4], cli: './target/debug/agistack-plugin',
          index: 'site/v3/index.json', state: 'market/release-state.json',
        });
      }
      break;
    }
    default:
      throw new Error('Expected keys, verify, or verify-preview');
  }
}
