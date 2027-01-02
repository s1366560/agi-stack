// Only consume versions already selected by the verified release dispatch.
// A retry must embed the original signed archive, including its signature time.
export const AUTOMATIONS = 'agistack.automations';
export const AUTOMATIONS_CAPABILITY = 'package:automations-v1';
export const COMPONENTS = ['agistack.orchestration', 'agistack.workflows'];

// Reject an old or partial plan even if it was created before the client
// readiness pass learned to defer a component together with the envelope.
export function checkAutomationRelease(items, baseline, view, trustedKeyIds, unavailable) {
  if (!view.published.has(AUTOMATIONS)) {
    if (!COMPONENTS.some(id => view.published.has(id))) return [];
    return [{ code: 'BLOCK_MISSING_AUTOMATION_ENVELOPE', plugin_id: AUTOMATIONS,
      message: `A component release must regenerate ${AUTOMATIONS}` }];
  }
  // A component is embedded by exact version, not by a range. Never silently
  // substitute an older visible version when a selected member was withdrawn.
  const packages = baseline?.visiblePackages ?? baseline?.packages;
  const issues = [];
  for (const id of COMPONENTS) {
    const item = items.find(i => i.plugin_id === id);
    if (item?.action === 'publish' && item.to_version) continue;
    const version = item?.to_version;
    const pkg = packages?.[id];
    const active = pkg?.validated_version ?? pkg?.latest_stable_version ?? pkg?.latest_prerelease_version;
    const digest = pkg?.version_digests?.[version] ?? (version === active ? pkg?.archive_sha256 : null);
    const receipt = item?.retained_archive;
    if (version && receipt?.version === version && digest && receipt.archive_sha256 !== digest) {
      issues.push({ code: 'BLOCK_RELEASE_STATE_LIVE_DIGEST_MISMATCH', plugin_id: id,
        message: `Signed archive digest for ${id}@${version} differs from the planned bundle member` });
      continue;
    }
    if (version && view.shipping.get(id) === version && !unavailable.has(id)
        && pkg?.trusted === true && !pkg.corrupted && trustedKeyIds?.includes(pkg.signer_key_id)
        && /^[a-f0-9]{64}$/.test(digest ?? '')) continue;
    issues.push({ code: 'BLOCK_MISSING_PUBLISHED_RELEASE', plugin_id: id,
      message: `Cannot bundle ${AUTOMATIONS} without a visible, trusted, installable archive for ${id}@${version ?? 'unknown'}` });
  }
  return issues;
}

export function automationArchiveDigest(verifiedIndex, id, version) {
  const packages = Array.isArray(verifiedIndex?.packages) ? verifiedIndex.packages.filter((p) => p?.id === id) : [];
  const versions = packages.length === 1 ? packages[0].versions : null;
  const matches = Array.isArray(versions) ? versions.filter((v) => v?.version === version) : [];
  const digest = matches.length === 1 ? matches[0].sha256 : null;
  if (typeof digest !== 'string' || !/^[a-f0-9]{64}$/.test(digest)) {
    throw new Error(`Missing unique verified archive digest for ${id}@${version}. `
      + 'Repair the signed v2 index separately from the original verified release before retrying the automation bundle. '
      + 'If the published version changed, replan instead. See docs/automation-package.md.');
  }
  return digest;
}

export function resolveAutomationInputs(dispatch, verifiedIndex) {
  return COMPONENTS.map((id) => {
    const staged = dispatch.publish_targets.filter((p) => p.plugin_id === id);
    const reused = dispatch.reuse_targets.filter((p) => p.plugin_id === id);
    if (staged.length + reused.length !== 1) throw new Error(`Expected one dispatched version of ${id}`);
    const target = staged[0] ?? reused[0];
    const { tag, version, pkg_file: file } = target;
    if (!/^[0-9A-Za-z+.-]+$/.test(version) || tag !== `${id}@${version}` || file !== `${id}-${version}.agipkg`) {
      throw new Error(`Invalid release target for ${id}`);
    }
    if (staged.length) return { tag, file, sha256: null };
    return { tag, file, sha256: automationArchiveDigest(verifiedIndex, id, version) };
  });
}

// A signed catalog entry can outlive its GitHub asset. Re-read the exact
// release before the transaction, while changesets are still intact.
export function reusedComponents(items) {
  if (!items.some(item => item.plugin_id === AUTOMATIONS && item.action === 'publish')) return [];
  return items.filter(item => COMPONENTS.includes(item.plugin_id) && item.action !== 'publish');
}

export function checkComponentAssets(items, releases) {
  const issues = [];
  for (const item of reusedComponents(items)) {
    const id = item.plugin_id;
    const version = item.to_version;
    const tag = `${id}@${version}`;
    const file = `${id}-${version}.agipkg`;
    const rows = Array.isArray(releases) ? releases.filter(r => r.tag_name === tag) : [];
    const assets = rows.length === 1 && !rows[0].draft
      ? rows[0].assets?.filter(asset => asset.name === file) ?? [] : [];
    const pin = item.retained_archive;
    if (assets.length !== 1 || assets[0].state !== 'uploaded' || !pin || pin.version !== version
        || assets[0].digest !== 'sha256:' + pin.archive_sha256) {
      issues.push({ code: 'BLOCK_MISSING_PUBLISHED_RELEASE', plugin_id: id,
        message: `Missing or mismatched GitHub release asset for ${tag}: ${file}` });
    }
  }
  return issues;
}
