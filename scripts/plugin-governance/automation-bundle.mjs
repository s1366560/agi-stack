// Only consume versions already selected by the verified release dispatch.
// A retry must embed the original signed archive, including its signature time.
export const AUTOMATIONS = 'agistack.automations';
export const AUTOMATIONS_CAPABILITY = 'package:automations-v1';
export const COMPONENTS = ['agistack.orchestration', 'agistack.workflows'];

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
