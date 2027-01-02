// Policy can suppress distribution of a particular archive, never release history.
import { existsSync, readFileSync } from 'node:fs';
import { parseSemver } from './semver.mjs';

export const EMPTY_POLICY = Object.freeze({ schema_version: 1, releases: Object.freeze([]) });

// A missing v3 endpoint can only bootstrap a legacy market. A v2 projection
// cannot account for hidden archives or releases requiring the new ABI.
export function assertIndexGeneration(ledger, version) {
  if (ledger?.live_index_version === 3 && version !== 3) {
    throw new Error('Refusing a signed market downgrade after the recorded v3 publication');
  }
}

export function readMarketPolicy(path) {
  if (!path || !existsSync(path)) return EMPTY_POLICY;
  const policy = JSON.parse(readFileSync(path, 'utf8'));
  indexMarketPolicy(policy);
  return policy;
}

export function indexMarketPolicy(policy, ledger = null) {
  if (policy?.schema_version !== 1 || !Array.isArray(policy.releases)
      || Object.keys(policy).length !== 2) throw new Error('Malformed market policy');
  const byTag = new Map();
  for (const entry of policy.releases) {
    const { plugin_id: id, version, archive_sha256: sha, state, reason } = entry ?? {};
    const tag = `${id}@${version}`;
    if (typeof id !== 'string' || id === 'host' || id.includes('..') || id.length > 128 || !/^[a-z0-9][a-z0-9._-]*$/.test(id)
        || typeof version !== 'string' || version.trim() !== version
        || typeof sha !== 'string' || !/^[0-9a-f]{64}$/.test(sha)
        || !['deprecated', 'retired', 'withdrawn', 'revoked'].includes(state)
        || typeof reason !== 'string' || !reason.trim() || Object.keys(entry).length !== 5
        || byTag.has(tag)) throw new Error(`Invalid or duplicate market policy for ${tag}`);
    parseSemver(version);
    const pkg = ledger?.packages?.[id];
    const pin = pkg?.version_digests?.[version] ?? (pkg?.release_tag === tag ? pkg.archive_sha256 : null);
    if (pin && pin !== sha) throw new Error(`Market policy digest mismatch for ${tag}`);
    byTag.set(tag, entry);
  }
  return byTag;
}

export function hiddenRelease(policyByTag, id, version) {
  const entry = policyByTag.get(`${id}@${version}`);
  return entry && entry.state !== 'deprecated' ? entry : null;
}

// Only explicit retirement of every recorded version permits removing the source.
export function fullyRetired(policyByTag, id, pkg) {
  const versions = new Set([...(pkg.exported_versions ?? []), ...Object.keys(pkg.version_digests ?? {}),
    pkg.latest_stable_version, pkg.latest_prerelease_version].filter(Boolean));
  return versions.size > 0 && [...versions].every((version) => {
    const tag = `${id}@${version}`;
    const entry = policyByTag.get(tag);
    const pin = pkg.version_digests?.[version] ?? (pkg.release_tag === tag ? pkg.archive_sha256 : null);
    return entry?.state === 'retired' && entry.archive_sha256 === pin;
  });
}
