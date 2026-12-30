// Only consume versions already selected by the verified release dispatch.
// A retry must embed the original signed archive, including its signature time.
export const AUTOMATIONS = 'agistack.automations';
export const AUTOMATIONS_CAPABILITY = 'package:automations-v1';
export const COMPONENTS = ['agistack.orchestration', 'agistack.workflows'];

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
    const published = verifiedIndex.packages
      .filter((p) => p.id === id)
      .flatMap((p) => p.versions.filter((v) => v.version === version));
    if (published.length !== 1 || !/^[a-f0-9]{64}$/.test(published[0].sha256)) {
      throw new Error(`Missing unique verified archive digest for ${tag}`);
    }
    return { tag, file, sha256: published[0].sha256 };
  });
}
