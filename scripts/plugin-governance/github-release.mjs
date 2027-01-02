// Production adapter. The workflow prepares every archive before calling this
// file, and generates the signed Pages indexes only after it exits successfully.
import { verifyDualIndexPublication } from '../check-market-publication.mjs';
import { generateStagedCatalog } from './candidate-index.mjs';
import { LINUX_TARGETS, restrictedMcp } from './restricted-mcp.mjs';
import { execFileSync } from 'node:child_process';
import { mkdirSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { fileURLToPath } from 'node:url';
import { MULTI_PLATFORM_TARGETS } from './dependency-graph.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { commitRelease, verifyExistingReleaseForIdempotentReuse } from './release-commit.mjs';
import { isPrerelease } from './semver.mjs';

function run(command, args) {
  return execFileSync(command, args, { encoding: 'utf8', maxBuffer: 64 * 1024 * 1024 });
}

export function publishGithubBatch({
  dispatch, dist, scratch, githubSha, repo, inventory, includePrerelease = true,
  preflight = options => verifyDualIndexPublication(generateStagedCatalog(options)),
  execute = run, cli = './target/debug/agistack-plugin',
}) {
  if (dispatch.status !== 'READY' || !Array.isArray(dispatch.publish_targets)
    || !/^[a-f0-9]{40}$/.test(githubSha) || !repo) throw new Error('Invalid publication context');
  const trustedKeys = new Set(inventory.trustedPublisherKeyIds);
  const keys = 'market/trusted-publishers.json';
  const inspect = (file) => JSON.parse(execute(cli, ['plugin', 'payload-digest', file, '--trusted-keys', keys]));
  const staged = new Map();
  for (const item of dispatch.publish_targets) {
    const { tag, plugin_id: id, version, pkg_file: name } = item;
    const plugin = inventory.byId.get(id);
    if (!plugin || staged.has(tag) || tag !== `${id}@${version}` || name !== `${id}-${version}.agipkg`) {
      throw new Error(`Invalid or duplicate release target ${tag}`);
    }
    const file = path.join(dist, name);
    const local = inspect(file);
    if (!local.trusted || !trustedKeys.has(local.signer_key_id)
      || local.plugin_id !== id || local.version !== version) throw new Error(`Untrusted or mismatched archive ${tag}`);
    for (const program of [...plugin.mcpPrograms, plugin.desktopHelperProgram, plugin.uiCompanionProgram].filter(Boolean)) {
      const required = restrictedMcp(plugin.manifest) ? LINUX_TARGETS : MULTI_PLATFORM_TARGETS;
      const variants = local.program_variants?.[program];
      if (!Array.isArray(variants) || variants.length !== required.length || required.some((target) => !variants.includes(target))) {
        throw new Error(`Missing native target for ${program} in ${tag}`);
      }
    }
    staged.set(tag, {
      ...item, file, prerelease: isPrerelease(version),
      signer_key_id: local.signer_key_id, checksums_sha256: local.checksums_sha256,
    });
  }
  if (staged.size === 0) return;
  mkdirSync(scratch, { recursive: true });

  // Only a successful, fully paginated response can establish absence. Draft
  // releases are visible to the publisher and must not be treated as missing.
  let snapshot;
  const refresh = () => {
    const pages = JSON.parse(execute('gh', ['api', '--paginate', '--slurp', `repos/${repo}/releases?per_page=100`]));
    if (!Array.isArray(pages) || !pages.length || !pages.every(Array.isArray)) throw new Error('Invalid release listing');
    snapshot = new Map();
    for (const row of pages.flat()) {
      if (typeof row.tag_name !== 'string' || typeof row.draft !== 'boolean' || !Array.isArray(row.assets)) {
        throw new Error('Malformed release metadata');
      }
      if (!staged.has(row.tag_name)) continue;
      if (snapshot.has(row.tag_name)) throw new Error(`Duplicate release ${row.tag_name}`);
      snapshot.set(row.tag_name, row);
    }
  };
  const adapter = {
    getExistingRelease(tag) {
      if (!snapshot) refresh();
      const row = snapshot.get(tag);
      if (!row) return null;
      const built = staged.get(tag);
      if (row.draft || row.assets.filter((asset) => asset.name === built.pkg_file && asset.state === 'uploaded').length !== 1) {
        return { draft: row.draft, missing_assets: [built.pkg_file] };
      }
      if (row.prerelease !== built.prerelease) throw new Error(`Release channel mismatch for ${tag}`);
      execute('gh', ['release', 'download', tag, '--pattern', built.pkg_file, '--dir', scratch, '--clobber']);
      const previous = path.join(scratch, built.pkg_file);
      execute(cli, ['plugin', 'verify', built.file, '--trusted-keys', keys, '--same-payload-as', previous]);
      return inspect(previous);
    },
    publishRelease(built) {
      try {
        execute('gh', ['release', 'create', built.tag, built.file,
          '--target', githubSha, '--title', built.tag, '--notes', `Official signed AGI Stack plugin package (${built.tag}).`,
          ...(built.prerelease ? ['--prerelease'] : [])]);
      } catch (err) {
        snapshot = null;
        // An interrupted create may have committed. Re-read before any retry.
        err.retryable = /timeout|timed out|connection reset|EOF|HTTP (?:429|5\d\d)/i.test(`${err.message} ${err.stderr ?? ''}`);
        throw err;
      }
    },
  };
  const pending = [];
  const verified = (built) => {
    const previous = adapter.getExistingRelease(built.tag);
    if (!previous) return false;
    const result = verifyExistingReleaseForIdempotentReuse(previous, built, trustedKeys);
    if (!result.ok) throw new Error(result.message);
    return true;
  };
  for (const built of staged.values()) {
    if (!verified(built)) pending.push(built);
  }
  // A late directory rejection must not leave an immutable but unpublished
  // release on GitHub. Include verified retries in the remote source.
  preflight({ pending, scratch, cli, includePrerelease });
  for (const built of pending) commitRelease(adapter, built, trustedKeys);
  if (pending.length) {
    refresh();
    for (const built of pending) {
      if (!verified(built)) throw new Error(`Published archive unavailable on read-back: ${built.tag}`);
    }
  }
}

if (fileURLToPath(import.meta.url) === process.argv[1]) {
  const env = process.env;
  if (env.PUBLISH !== 'true' || env.GITHUB_REF !== 'refs/heads/main' || env.GITHUB_EVENT_NAME === 'pull_request') {
    throw new Error('Official releases require the main publication workflow');
  }
  const [dispatchPath, dist, scratch] = process.argv.slice(2);
  publishGithubBatch({
    dispatch: JSON.parse(readFileSync(dispatchPath, 'utf8')),
    githubSha: env.GITHUB_SHA, repo: env.GITHUB_REPOSITORY, dist, scratch,
    inventory: loadWorkspaceInventory(process.cwd()),
    includePrerelease: env.INCLUDE_PRERELEASE !== 'false',
  });
}
