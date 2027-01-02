// A release PR has no signing material. Merge the actual unsigned package
// manifests into the index regenerated from existing signed archives. On
// main, run the full exporter with the signed local files as a second source.
import { execFileSync } from 'node:child_process';
import { copyFileSync, mkdirSync, readFileSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';
import { AUTOMATIONS } from './automation-bundle.mjs';
import { checkCatalogReleases } from './release-dependencies.mjs';

const read = file => JSON.parse(readFileSync(file, 'utf8'));

export function checkPreviewCandidates(index, state, dispatch, inspect) {
  if (dispatch.status !== 'READY' || !Array.isArray(dispatch.publish_targets)) {
    throw new Error('Expected a verified candidate dispatch');
  }
  const staged = structuredClone(index);
  const targets = [];
  for (const { plugin_id: id, version, pkg_file: file } of dispatch.publish_targets) {
    if (file !== id + '-' + version + '.agipkg' || targets.some(t => t.id === id)) {
      throw new Error('Invalid candidate ' + id);
    }
    targets.push({ id, version });
    // The envelope is generated only after signing. Its fixed no-op manifest
    // has no host dependency edges. Dispatch checks both nested archives.
    const candidate = id === AUTOMATIONS
      ? { plugin_id: id, version, dependency_metadata: { provides: [], dependencies: [] } }
      : inspect(file);
    const metadata = candidate.dependency_metadata;
    if (candidate.plugin_id !== id || candidate.version !== version
        || !Array.isArray(metadata?.provides) || !Array.isArray(metadata?.dependencies)) {
      throw new Error('Invalid candidate manifest ' + id);
    }
    let pkg = staged.packages.find(entry => entry.id === id);
    if (!pkg) {
      pkg = { id, version, versions: [] };
      staged.packages.push(pkg);
    }
    pkg.versions = [{ ...metadata, version }, ...pkg.versions.filter(v => v.version !== version)];
    pkg.version = version;
  }
  checkCatalogReleases(staged, targets, state);
}

export function verifyPreviewGraph({ dispatch, index, state, cli, dist }) {
  checkPreviewCandidates(read(index), read(state), read(dispatch), file =>
    JSON.parse(execFileSync(cli, ['plugin', 'payload-digest', join(dist, file)], { encoding: 'utf8' })));
}

// Keep the test index out of the Pages staging directory. Use the byte-exact
// files that will be uploaded. GitHub retries already present in the remote
// source have been verified against the local payload and are not overlaid.
export function generateStagedCatalog({ pending, scratch, cli, root = process.cwd(), includePrerelease = true }) {
  const site = join(scratch, 'prospective');
  const staged = join(site, 'candidates');
  mkdirSync(staged, { recursive: true });
  const sources = join(site, 'sources.yaml');
  const keys = join(root, 'market/trusted-publishers.json');
  copyFileSync(keys, join(site, 'trusted-publishers.json'));
  const content = readFileSync(join(root, 'market/sources.yaml'), 'utf8');
  writeFileSync(sources, !pending.length ? content : content.trimEnd() + '\n  - kind: directory\n    path: candidates\n' +
    '    base_url: https://staging.invalid/packages\n');
  for (const item of pending) copyFileSync(item.file, join(staged, item.pkg_file));
  const index = join(site, 'index.json');
  const v2Index = join(site, 'v2/index.json');
  const v3Index = join(site, 'v3/index.json');
  const policy = join(root, 'market/host-compatibility.json');
  const marketPolicyPath = join(root, 'plugins/market-policy.json');
  execFileSync(cli, ['plugin', 'index-gen', '--input', sources, '--output', index,
    '--v2-output', v2Index, '--v3-output', v3Index, '--policy', marketPolicyPath,
    '--compat-policy', policy, '--title', 'AGI Stack Official Market',
    ...(includePrerelease ? ['--include-prerelease'] : [])], { stdio: 'inherit' });
  return {
    host: cli, index, v2Index, v3Index, marketPolicyPath, policy, keys,
    plugins: join(root, 'plugins'), releaseState: join(root, 'market/release-state.json'),
    releasePlan: join(root, 'market/release-plan.json'),
    requireSignatures: false, requireWorkspaceReleases: true,
  };
}
