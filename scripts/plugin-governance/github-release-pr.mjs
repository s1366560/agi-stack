// The official Pages catalog and the PR target must refer to the same project.
// Local previews never instantiate a GitHub client or fetch public metadata.
import { execFileSync } from 'node:child_process';
import { createHash } from 'node:crypto';
import { isDeepStrictEqual } from 'node:util';
import { mkdtempSync, readFileSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { reusedComponents } from './automation-bundle.mjs';
import { resolve } from 'node:path';
import { loadBaseline, normalizeBaselineDocument } from './baseline.mjs';
import { fetchLiveIndex } from './fetch-live-index.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { archiveReceipt, createPayloadProbe } from './payload-probe.mjs';
import { evaluatePublishDispatch } from './publish-dispatch.mjs';
import { evaluatePublisherGate, fetchGithubDesktopReleases } from './publisher-gate.mjs';
import { orchestrateReleasePr } from './release-pr.mjs';
import { compareSemver, isPrerelease } from './semver.mjs';

const REPO = 's1366560/agi-stack';
const PULLS = 'repos/' + REPO + '/pulls';
const RELEASE_BRANCH = /^release\/plugins\/[0-9a-zA-Z._-]+-\d+$/;

function git(root, ...args) {
  return execFileSync('git', args, { cwd: root, encoding: 'utf8', stdio: ['ignore', 'pipe', 'pipe'] }).trim();
}

function checkOfficialOrigin(root) {
  for (const flags of [[], ['--push']]) {
    const url = git(root, 'remote', 'get-url', ...flags, '--all', 'origin');
    if (!['https://github.com/', 'git@github.com:', 'ssh://git@github.com/']
      .some(prefix => [prefix + REPO, prefix + REPO + '.git'].includes(url))) {
      throw new Error('origin must fetch and push only github.com/' + REPO);
    }
  }
}

function github(root, endpoint, method = 'GET', body = null) {
  const list = endpoint.includes('?state=all');
  const args = ['api', '--hostname', 'github.com', endpoint];
  if (list) {
    // Filter before buffering, keeping only the few release branches per page.
    args.push('--paginate', '--jq',
      '.[] | select(.head.ref | startswith("release/plugins/")) | {number,state,html_url,base:{ref:.base.ref},head:{sha:.head.sha,ref:.head.ref,repo:{full_name:.head.repo.full_name}}} | @json');
  }
  if (body) args.push('--method', method, '--input', '-');
  const output = execFileSync('gh', args, {
    cwd: root, encoding: 'utf8', input: body ? JSON.stringify(body) : undefined,
    maxBuffer: 8 * 1024 * 1024, stdio: ['pipe', 'pipe', 'pipe'],
  });
  return list ? output.trim().split(/\r?\n/).filter(Boolean).map(line => JSON.parse(line)) : JSON.parse(output);
}

export function createGithubPrClient(root, {
  api = (...args) => github(root, ...args), checkOrigin = checkOfficialOrigin,
} = {}) {
  checkOrigin(root);
  const expected = git(root, 'rev-parse', 'refs/heads/main');
  function checkBase() {
    const current = git(root, 'ls-remote', '--exit-code', '--heads', 'origin', 'refs/heads/main').split(/\s/)[0];
    if (current !== expected || git(root, 'rev-parse', 'refs/heads/main') !== expected) {
      throw new Error('origin/main changed; update main and prepare the candidates again');
    }
  }
  checkBase();
  const observed = new Map();
  let all;
  function listAllPrs() {
    all ??= api(PULLS + '?state=all&base=main&per_page=100')
      .filter(row => row.head?.repo?.full_name === REPO && row.base?.ref === 'main' && RELEASE_BRANCH.test(row.head.ref))
      .map(row => ({ number: row.number, branch: row.head.ref, base: row.base.ref,
        head_sha: row.head.sha, state: row.state, url: row.html_url }));
    return all;
  }
  return {
    checkBase,
    listAllPrs,
    listOpenReleasePrs() {
      return listAllPrs().filter(pr => pr.state === 'open').map(pr => {
        // Trust only the GitHub head commit, never the editable body or a stale local branch.
        git(root, 'fetch', '--no-tags', 'origin', 'refs/heads/' + pr.branch);
        if (!/^[a-f0-9]{40}$/.test(pr.head_sha) || git(root, 'rev-parse', 'FETCH_HEAD') !== pr.head_sha) {
          throw new Error('Release PR head changed during planning');
        }
        const plan = JSON.parse(git(root, 'show', pr.head_sha + ':market/release-plan.json'));
        observed.set(pr.number, pr);
        return { ...pr, plan_sha256: plan.plan_sha256 };
      });
    },
    createPr(pr) {
      const row = api(PULLS, 'POST', { title: pr.title, head: pr.branch, base: pr.base, body: pr.body });
      if (!Number.isSafeInteger(row.number) || row.head?.sha !== git(root, 'rev-parse', pr.branch)) {
        throw new Error('GitHub returned an unexpected Release PR head');
      }
      return { ...pr, number: row.number, url: row.html_url };
    },
    closePr(number) {
      const prior = observed.get(number);
      if (!prior) throw new Error('Refusing to close an unknown PR');
      checkBase();
      const endpoint = PULLS + '/' + number;
      const row = api(endpoint);
      if (row.state !== 'open' || row.base?.ref !== 'main' || row.head?.repo?.full_name !== REPO
        || row.head.ref !== prior.branch || row.head.sha !== prior.head_sha) {
        throw new Error('Release PR changed during planning');
      }
      api(endpoint, 'PATCH', { state: 'closed' });
    },
  };
}

// Only query exact tags outside the dry run. Older GitHub assets may lack
// a recorded digest, in which case compare their actual downloaded bytes.
export function fetchComponentReleases(items, {
  lookup = tag => github(process.cwd(), `repos/${REPO}/releases/tags/${encodeURIComponent(tag)}`),
  download = (tag, name, dir) => execFileSync('gh', ['release', 'download', tag, '--repo', REPO,
    '--pattern', name, '--dir', dir], { stdio: 'pipe' }),
} = {}) {
  return reusedComponents(items).map(({ plugin_id: id, to_version: version }) => {
    const tag = `${id}@${version}`;
    const name = `${id}-${version}.agipkg`;
    const release = lookup(tag);
    const assets = release.assets?.filter(asset => asset.name === name) ?? [];
    if (assets.length === 1 && !assets[0].digest && assets[0].state === 'uploaded') {
      const dir = mkdtempSync(resolve(tmpdir(), 'release-member-'));
      try {
        download(tag, name, dir);
        assets[0].digest = 'sha256:' + createHash('sha256').update(readFileSync(resolve(dir, name))).digest('hex');
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    }
    return release;
  });
}

// A missing v2 reverse edge cannot be inferred from the candidate source.
// Before writing a real PR, resolve every unknown historical manifest from
// the signed archive, including callers which disappeared from this checkout.
// Offline previews never invoke this adapter.
export function withPublishedFallback(probe, { root, cli, verifiedCatalog, download = (tag, name, dir) => {
  execFileSync('gh', ['release', 'download', tag, '--repo', REPO, '--pattern', name, '--dir', dir],
    { stdio: 'pipe' });
} }) {
  const lookup = probe.published;
  const seen = new Map();
  probe.published = (id, version, pkg) => {
    const tag = id + '@' + version;
    if (seen.has(tag)) return seen.get(tag);
    let receipt = lookup(id, version, pkg);
    const live = verifiedCatalog?.packages[id];
    const metadata = live?.dependency_metadata?.[version];
    const digest = archiveReceipt(pkg, version);
    if (!receipt && live?.trusted && !live.corrupted && metadata && digest && live.version_digests[version] === digest) {
      receipt = { version, archive_sha256: digest, dependency_metadata: metadata };
    }
    if (!receipt) {
      const dir = mkdtempSync(resolve(tmpdir(), 'release-input-'));
      try {
        download(tag, id + '-' + version + '.agipkg', dir);
        const fetched = createPayloadProbe({ root, cli, publishedDir: dir });
        receipt = fetched.published(id, version, pkg);
        if (!receipt) throw new Error('Could not verify historical release ' + tag);
      } finally {
        rmSync(dir, { recursive: true, force: true });
      }
    }
    seen.set(tag, receipt);
    return receipt;
  };
}

function assertReconciled(root, baseline, { index, sig }) {
  const dispatch = evaluatePublishDispatch({
    repoRoot: root, v2Bytes: index, v2SigBytes: sig, requireV2Signature: true, requirePayload: true,
  });
  if (dispatch.status !== 'READY' || dispatch.publish_targets.length || dispatch.index_repair_targets.length) {
    throw new Error('Finish pending market publication and release-state refresh first: ' + JSON.stringify(dispatch.blockers));
  }
  const catalog = JSON.parse(index.toString('utf8'));
  for (const pkg of catalog.packages) {
    const entry = baseline.packages[pkg.id];
    for (const { version } of pkg.versions) {
      const latest = isPrerelease(version) ? entry?.latest_prerelease_version : entry?.latest_stable_version;
      if (!latest || compareSemver(latest, version) < 0) {
        throw new Error('Refresh market/release-state.json before allocating versions: ' + pkg.id + '@' + version);
      }
    }
  }
  return catalog;
}

// Apply the version projection in memory. The publisher must see the new
// versions, otherwise its existing-archive path skips Desktop proof checks.
function publisherGate(options, inventory, index, state, plan) {
  const targets = new Map(plan.items.filter(item => item.action === 'publish')
    .map(item => [item.plugin_id, item.to_version]));
  const officialPlugins = inventory.officialPlugins.map(plugin => {
    const version = targets.get(plugin.id);
    return version ? { ...plugin, version, manifest: { ...plugin.manifest, version } } : plugin;
  });
  return evaluatePublisherGate({
    inventory: { ...inventory, officialPlugins }, v2Index: index, releaseState: state, releasePlan: plan,
    policy: options.hostCompatibilityPolicy, clientReleases: options.clientReleases,
    trustedClientKeys: options.trustedClientKeys,
  });
}

export async function runReleasePr(root, opts, {
  fetchCatalog = fetchLiveIndex, fetchClients = fetchGithubDesktopReleases, createClient = createGithubPrClient,
  fetchComponents = fetchComponentReleases, downloadHistorical,
} = {}) {
  const inputs = ['root', 'plugin', 'release-group', 'candidate-dir', 'published-dir', 'plugin-cli', 'client-releases'];
  for (const [key, value] of Object.entries(opts)) {
    if (value === undefined) continue;
    if (inputs.includes(key) ? typeof value !== 'string' || !value.trim()
      : !['dry-run', 'write'].includes(key) || value !== true) {
      throw new Error('Invalid release-pr option --' + key);
    }
  }
  if (Boolean(opts.plugin) === Boolean(opts['release-group'])) {
    throw new Error('Select exactly one --plugin or --release-group');
  }
  if (!opts['published-dir'] || !opts['candidate-dir']) throw new Error('Provide --published-dir and --candidate-dir');
  if (opts.write && opts['dry-run']) throw new Error('Cannot combine --write and --dry-run');
  if (opts.write && git(root, 'status', '--porcelain')) {
    throw new Error('Cannot create a Release PR from a dirty git worktree');
  }
  if (opts.write && git(root, 'branch', '--show-current') !== 'main') {
    throw new Error('Check out main before creating a Release PR');
  }
  const prClient = opts.write ? createClient(root) : null;
  const inventory = loadWorkspaceInventory(root);
  const liveBaseline = loadBaseline(resolve(root, 'market/release-state.json'), { trustedKeyIds: inventory.trustedPublisherKeyIds });
  const read = file => JSON.parse(readFileSync(resolve(root, file), 'utf8'));
  const options = {
    repoRoot: root, liveBaseline, pluginId: opts.plugin, releaseGroup: opts['release-group'],
    payloadProbe: createPayloadProbe({
      root, publishedDir: opts['published-dir'], candidateDir: opts['candidate-dir'], cli: opts['plugin-cli'],
    }),
    clientReleases: opts['client-releases'] ? read(opts['client-releases']) : [],
    trustedClientKeys: read('apps/desktop/update-trusted-keys.json'),
    hostCompatibilityPolicy: read('market/host-compatibility.json'),
  };
  if (!Array.isArray(options.clientReleases)) throw new Error('--client-releases must contain a JSON array');
  const preview = () => orchestrateReleasePr({ ...options, dryRun: true });
  let result = preview();
  const missing = result.plan?.blockers.some(issue => issue.code === 'BLOCK_UNVERIFIED_DEPENDENCY');
  if (!opts.write || (result.action === 'BLOCKED' && !missing)) return result;
  const index = assertReconciled(root, liveBaseline, await fetchCatalog());
  // The signed index can be newer than the local ledger. Never download an
  // unrelated historical archive to reconstruct already signed edges.
  const verifiedCatalog = normalizeBaselineDocument(index, { trustedKeyIds: inventory.trustedPublisherKeyIds });
  withPublishedFallback(options.payloadProbe, { root, cli: opts['plugin-cli'], verifiedCatalog, download: downloadHistorical });
  if (missing) {
    const before = result.plan;
    result = preview();
    const inputs = plan => plan.items.map(i => [i.plugin_id, i.content_digest, i.payload_comparison]);
    if (!isDeepStrictEqual(inputs(before), inputs(result.plan))) {
      return { action: 'BLOCKED', reason: 'BLOCK_RELEASE_PLAN_CHANGED', plan: result.plan };
    }
    if (result.action === 'BLOCKED') return result;
  }
  const state = read('market/release-state.json');
  const check = () => publisherGate(options, inventory, index, state, result.plan);
  let gate = check();
  if (!opts['client-releases'] && (result.plan.summary.deferred_waiting_for_client
    || gate.blockers.some(b => b.code === 'BLOCK_CLIENT_NOT_RELEASED'))) {
    options.clientReleases = await fetchClients();
    result = preview();
    gate = check();
  }
  if (['BLOCKED', 'DEFERRED_WAITING_FOR_CLIENT'].includes(result.action)) return result;
  if (gate.status !== 'READY') {
    return { action: 'BLOCKED', reason: 'BLOCK_PUBLISHER_GATE', blockers: gate.blockers, plan: result.plan };
  }
  return orchestrateReleasePr({
    ...options, remote: 'origin', prClient, fetchComponents, expectedPlanSha256: result.plan.plan_sha256,
  });
}
