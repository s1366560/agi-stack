// Compare packages at the previously published version, before allocating a
// new version. The Rust verifier validates the archive and its CHECKSUMS file.
// Detached signatures and their timestamps are deliberately outside that file.
import { execFileSync } from 'node:child_process';
import { existsSync } from 'node:fs';
import path from 'node:path';
import { AUTOMATIONS, COMPONENTS } from './automation-bundle.mjs';
import { isPrerelease } from './semver.mjs';

const SHA256 = /^[0-9a-f]{64}$/;

export function archiveReceipt(base, version) {
  const activeVersion = base.release_tag?.split('@').at(-1)
    ?? base.validated_version ?? base.latest_stable_version ?? base.latest_prerelease_version;
  return base.version_digests?.[version] ?? (version === activeVersion ? base.archive_sha256 : null);
}

export function createPayloadProbe({ root, publishedDir, candidateDir, cli = 'target/debug/agistack-plugin' }) {
  const executable = path.resolve(root, cli);
  const keys = path.join(root, 'market/trusted-publishers.json');
  const inspect = (file, published) => JSON.parse(execFileSync(executable, [
    'plugin', 'payload-digest', file, ...(published ? ['--trusted-keys', keys] : []),
  ], { encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }));

  const compare = (plugin, node, base) => {
    const version = isPrerelease(plugin.version)
      ? base.latest_prerelease_version ?? base.latest_stable_version
      : base.latest_stable_version ?? base.latest_prerelease_version;
    const tag = `${plugin.id}@${version}`;
    const file = `${plugin.id}-${version}.agipkg`;
    const prior = path.resolve(root, publishedDir, file);
    const candidate = path.resolve(root, candidateDir, file);
    if (!existsSync(prior) || !existsSync(candidate)) {
      return { status: 'missing', reason: `Missing published archive or same-version candidate for ${tag}` };
    }
    let left;
    let right;
    try {
      left = inspect(prior, true);
      right = inspect(candidate, false);
    } catch (err) {
      return { status: 'corrupted', reason: `Cannot verify ${tag}: ${err.stderr?.trim() || err.message}` };
    }
    if (left.trusted !== true || left.signer_key_id !== base.signer_key_id
      || (right.signer_key_id != null && right.signer_key_id !== left.signer_key_id)) {
      return { status: 'signer_mismatch', reason: `Unexpected signer for ${tag}` };
    }
    if ([left, right].some((entry) => entry.plugin_id !== plugin.id || entry.version !== version
      || !SHA256.test(entry.checksums_sha256) || !SHA256.test(entry.archive_sha256))
      || left.archive_sha256 !== archiveReceipt(base, version)) {
      return { status: 'corrupted', reason: `Identity or immutable archive digest mismatch for ${tag}` };
    }
    const programs = [...plugin.mcpPrograms, plugin.desktopHelperProgram, plugin.uiCompanionProgram].filter(Boolean);
    // Native modules without an inspectable, per-target program table have no comparison evidence.
    const verifiedVariants = node.targetVariants.filter((target) =>
      (target === 'portable' || programs.length > 0) &&
      programs.every((name) => [left, right].every((entry) =>
        Array.isArray(entry.program_variants?.[name]) && entry.program_variants[name].includes(target))));
    const changed = left.checksums_sha256 !== right.checksums_sha256;
    return {
      status: 'ok',
      verifiedVariants,
      // A full-archive difference does not identify an individual CPU target.
      changedVariants: changed ? ['package'] : [],
      checksumsSha256: right.checksums_sha256,
      signerKeyId: left.signer_key_id,
      comparison: {
        version,
        archive_sha256: left.archive_sha256,
        published_checksums_sha256: left.checksums_sha256,
        candidate_checksums_sha256: right.checksums_sha256,
        verified_variants: verifiedVariants,
      },
    };
  };
  // Reused inputs have no new candidate. Verify the original package against
  // its receipt and read edges from the very bytes authenticated by the CLI.
  function archivePath(id, version) {
    const filename = `${id}-${version}.agipkg`;
    return /[\\/]/.test(filename) ? null : path.resolve(root, publishedDir, filename);
  }
  compare.published = (id, version, base) => {
    const file = archivePath(id, version);
    if (!file) return null;
    try {
      const entry = inspect(file, true);
      const metadata = entry.dependency_metadata;
      if (entry.plugin_id !== id || entry.version !== version || entry.trusted !== true
          || !SHA256.test(entry.archive_sha256) || entry.archive_sha256 !== archiveReceipt(base, version)
          || !Array.isArray(metadata?.dependencies) || !Array.isArray(metadata.provides)) return null;
      return { version, archive_sha256: entry.archive_sha256, dependency_metadata: metadata };
    } catch {
      return null;
    }
  };
  // Reverse consumers are not inputs to the build. Only probe those whose
  // original archives already exist locally, without fetching other packages.
  compare.published.hasLocal = (id, version) => {
    const file = archivePath(id, version);
    return file !== null && existsSync(file);
  };
  return compare;
}

export function checkComparisons(plan, state, graph) {
  const issues = [];
  for (const item of plan.items) {
    const base = state.packages[item.plugin_id];
    if (!base || (item.action !== 'publish' && item.verdict !== 'REUSE_NOOP_DIFF')) continue;
    // An unchanged envelope is regenerated after signing changed components.
    // Its staged bytes do not exist at planning time. The changed component
    // still needs its own proof and dispatch verifies all reused components.
    const generated = item.plugin_id === AUTOMATIONS && item.action === 'publish'
      && item.verdict === 'PLAN_TRANSITIVE_PATCH' && item.bump_source === 'transitive'
      && COMPONENTS.every(id => plan.items.some(i => i.plugin_id === id && i.to_version
        && ['publish', 'reuse', 'deferred_not_selected'].includes(i.action)))
      && plan.items.some(i => COMPONENTS.includes(i.plugin_id) && i.action === 'publish');
    const proof = item.payload_comparison;
    if (generated && !proof) continue;
    const node = graph.nodes.get(item.plugin_id);
    if (!proof || !node || typeof proof.version !== 'string'
      || ![base.latest_stable_version, base.latest_prerelease_version].includes(proof.version)
      || !SHA256.test(proof.archive_sha256)
      || proof.archive_sha256 !== archiveReceipt(base, proof.version)
      || !SHA256.test(proof.published_checksums_sha256) || !SHA256.test(proof.candidate_checksums_sha256)
      || !Array.isArray(proof.verified_variants) || node.targetVariants.some((t) => !proof.verified_variants.includes(t))
      || (item.action === 'reuse' && proof.version !== item.to_version)
      || (!generated && item.bump_source !== 'graduate'
        && (item.action === 'reuse') !== (proof.published_checksums_sha256 === proof.candidate_checksums_sha256))) {
      issues.push({ code: 'BLOCK_INVALID_PAYLOAD_COMPARISON', plugin_id: item.plugin_id,
        message: `Missing or inconsistent same-version payload comparison for ${item.plugin_id}` });
    }
  }
  return issues;
}
