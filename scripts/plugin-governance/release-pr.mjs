// Unified Release PR orchestrator enforcing monotonic non-force-push branches,
// idempotent re-runs on identical plan_sha256, stale PR superseding, and
// post-transaction self-validation prior to push.
import { execFileSync } from 'node:child_process';
import { existsSync, readFileSync } from 'node:fs';
import path from 'node:path';
import { loadChangesets, selectReleaseScope } from './changesets.mjs';
import { detectChanges } from './change-detector.mjs';
import { resolvePluginGraph } from './dependency-graph.mjs';
import { loadWorkspaceInventory } from './inventory.mjs';
import { verifyReleasePlan } from './plan-validator.mjs';
import { applyReleasePlanTransaction } from './tx-sync.mjs';
import { buildReleasePlan, computePlanSha256, formatPlanMarkdown } from './version-planner.mjs';

const RELEASE_BRANCH_RE = /release\/plugins\/[0-9a-zA-Z._-]+-(\d+)$/;

function runGit(cwd, args) {
  return execFileSync('git', args, {
    cwd,
    encoding: 'utf8',
    stdio: ['ignore', 'pipe', 'pipe'],
  }).trim();
}

function isGitRepo(cwd) {
  return existsSync(path.join(cwd, '.git'));
}

function nextMonotonicBranchName(cwd, shortSha, prClient, remote = null) {
  let maxSeq = 0;
  const recordSeq = (name) => {
    const match = RELEASE_BRANCH_RE.exec(String(name ?? ''));
    if (match) {
      const seq = Number(match[1]);
      if (Number.isInteger(seq) && seq > maxSeq) maxSeq = seq;
    }
  };

  if (isGitRepo(cwd)) {
    const refs = runGit(cwd, [
      'for-each-ref',
      '--format=%(refname:short)',
      'refs/heads/release/plugins',
      'refs/remotes',
    ]);
    for (const line of refs.split(/\r?\n/)) {
      if (line.includes('release/plugins/')) recordSeq(line.trim());
    }
    if (remote) {
      try {
        const remoteRefs = runGit(cwd, ['ls-remote', '--heads', remote, 'release/plugins/*']);
        for (const line of remoteRefs.split(/\r?\n/)) {
          if (line.includes('release/plugins/')) recordSeq(line.trim());
        }
      } catch {
        // Offline or unreachable remote: fall back to local refs and PR client records
      }
    }
  }
  const allPrs = typeof prClient?.listAllPrs === 'function'
    ? prClient.listAllPrs()
    : (prClient?.listOpenReleasePrs?.() ?? []);
  for (const pr of allPrs) recordSeq(pr.branch);

  return `release/plugins/${shortSha}-${maxSeq + 1}`;
}

function readPlanFromRef(cwd, refName) {
  try {
    const raw = runGit(cwd, ['show', `${refName}:market/release-plan.json`]);
    return JSON.parse(raw);
  } catch {
    return null;
  }
}

function readBranchPlan(cwd, branchName, remote) {
  if (!isGitRepo(cwd)) return null;
  const direct = readPlanFromRef(cwd, branchName);
  if (direct) return direct;
  if (remote) {
    const trackingRef = `${remote}/${branchName}`;
    const tracked = readPlanFromRef(cwd, trackingRef);
    if (tracked) return tracked;
    try {
      runGit(cwd, ['fetch', '--no-tags', remote, `refs/heads/${branchName}:refs/remotes/${remote}/${branchName}`]);
      return readPlanFromRef(cwd, trackingRef);
    } catch {
      return null;
    }
  }
  return null;
}

// A scoped refresh owns only the exact selection in the existing branch's
// plan. Treat an unavailable branch or a changed group as another release.
function ownsPendingPr(pr, baseBranch, scope, pending) {
  if (!scope) return !pending?.scope;
  if (pr.base !== baseBranch) return false;
  if (pending?.status !== 'READY' || pending.schema_version !== 1
    || pending.plan_sha256 !== pr.plan_sha256
    || JSON.stringify(pending.scope) !== JSON.stringify(scope)) return false;
  try {
    return computePlanSha256(pending) === pr.plan_sha256
      && pending.items.every(item => scope.plugin_ids.includes(item.plugin_id)
        !== (item.action === 'deferred_not_selected'));
  } catch {
    return false;
  }
}

// A merge removes the PR from the open list before publication completes.
// Keep its plan available for recovery until all targets appear in the
// trusted baseline. A ledger refresh may leave a fulfilled plan on disk.
function hasPendingPlan(root, scope, baseline) {
  const file = path.join(root, 'market/release-plan.json');
  if (!existsSync(file)) return false;
  const prior = JSON.parse(readFileSync(file, 'utf8'));
  if (!scope && !prior.scope) return false;
  if (prior.status !== 'READY' || computePlanSha256(prior) !== prior.plan_sha256) return true;
  return prior.items.some(item => {
    if (item.action !== 'publish') return false;
    const entry = baseline.packages[item.plugin_id];
    return !entry || ![
      entry.latest_stable_version, entry.latest_prerelease_version, ...(entry.exported_versions ?? []),
    ].includes(item.to_version);
  });
}

function formatReleasePrTitle(plan) {
  const count = plan.summary.publish;
  return `chore(plugins): release ${count} plugin${count === 1 ? '' : 's'} (${plan.plan_id})`;
}

export function orchestrateReleasePr({
  repoRoot,
  baseBranch = 'main',
  remote = null,
  liveBaseline,
  payloadProbe = null,
  prClient,
  dryRun = false,
  forceVerifyUnchanged = false,
  pluginId,
  releaseGroup,
  clientReleases = null,
  trustedClientKeys = null,
  hostCompatibilityPolicy = null,
  expectedPlanSha256 = null,
  fetchComponents = null,
}) {
  const root = path.resolve(repoRoot);
  const gitAvailable = isGitRepo(root);
  const baseSha = gitAvailable ? runGit(root, ['rev-parse', baseBranch]) : '00000000';
  if (gitAvailable) {
    const headSha = runGit(root, ['rev-parse', 'HEAD']);
    if (headSha !== baseSha) {
      throw new Error(
        `HEAD (${headSha.slice(0, 8)}) does not match baseBranch '${baseBranch}' (${baseSha.slice(0, 8)}); checkout '${baseBranch}' before orchestrating Release PRs`,
      );
    }
    if (!dryRun && runGit(root, ['status', '--porcelain']).length > 0) {
      throw new Error(
        'Cannot create Release PR from a dirty git worktree; commit or stash uncommitted changes first',
      );
    }
  }
  const shortSha = baseSha.slice(0, 8);

  const inventory = loadWorkspaceInventory(root);
  const graph = resolvePluginGraph(root, inventory);
  const changesets = loadChangesets(root, { knownPluginIds: new Set(inventory.byId.keys()) });
  const scope = selectReleaseScope(inventory, changesets, pluginId, releaseGroup);
  const detections = detectChanges({
    scope,
    requirePayload: Boolean(scope),
    inventory,
    graph,
    baseline: liveBaseline,
    changesets,
    payloadProbe,
    forceVerifyUnchanged,
    mode: 'plan',
  });
  const plan = buildReleasePlan({
    inspectPublished: payloadProbe?.published,
    scope,
    inventory,
    graph,
    baseline: liveBaseline,
    changesets,
    detections,
    mode: 'plan',
    sourceSha: baseSha,
    clientReleases,
    trustedClientKeys,
    hostCompatibilityPolicy,
  });

  if (!['READY', 'NO_CHANGES'].includes(plan.status)) {
    return { action: plan.status, plan, closed_prs: [] };
  }

  if (expectedPlanSha256 && expectedPlanSha256 !== plan.plan_sha256) {
    return { action: 'BLOCKED', reason: 'BLOCK_RELEASE_PLAN_CHANGED', plan, closed_prs: [] };
  }

  if (hasPendingPlan(root, scope, liveBaseline)) {
    return { action: 'BLOCKED', reason: 'BLOCK_RELEASE_PLAN_PENDING', plan, closed_prs: [] };
  }
  const openPrs = prClient?.listOpenReleasePrs?.() ?? [];
  const pending = new Map(openPrs.map(pr => [
    pr.number, RELEASE_BRANCH_RE.exec(pr.branch)?.index !== 0 ? null
      : pr.head_sha ? readPlanFromRef(root, pr.head_sha) : readBranchPlan(root, pr.branch, remote),
  ]));
  const conflicts = openPrs.filter(pr => !ownsPendingPr(pr, baseBranch, scope, pending.get(pr.number)));
  if (conflicts.length) {
    if (plan.status === 'NO_CHANGES') return { action: 'NO_CHANGES', plan, closed_prs: [] };
    return {
      action: 'BLOCKED',
      reason: 'BLOCK_RELEASE_PR_PENDING',
      blocking_prs: conflicts.map(pr => pr.number),
      plan,
      closed_prs: [],
    };
  }
  if (plan.status === 'NO_CHANGES') {
    const closedPrs = [];
    if (!dryRun && prClient) {
      for (const oldPr of openPrs) {
        prClient.closePr(oldPr.number, scope
          ? 'Closed: no remaining changes in this release scope.'
          : 'Closed: main has no remaining releasable plugin changes.');
        closedPrs.push(oldPr.number);
      }
    }
    return { action: 'NO_CHANGES', plan, closed_prs: closedPrs };
  }

  // Idempotency: reuse open Release PR with identical content-addressed plan_sha256
  const matchingPr = openPrs.find(
    (pr) => pr.plan_sha256 === plan.plan_sha256
      && (!gitAvailable || pending.get(pr.number)?.plan_sha256 === plan.plan_sha256),
  );
  if (matchingPr) {
    const closedPrs = [];
    if (!dryRun && prClient) {
      for (const other of openPrs) {
        if (other.number === matchingPr.number) continue;
        prClient.closePr(other.number, `Superseded by active Release PR #${matchingPr.number} (${plan.plan_id}).`);
        closedPrs.push(other.number);
      }
    }
    return { action: 'NOOP_EXISTING_PR', pr: matchingPr, plan, closed_prs: closedPrs };
  }

  const branchName = nextMonotonicBranchName(root, shortSha, prClient, remote);
  const prTitle = formatReleasePrTitle(plan);
  const prBody = [
    formatPlanMarkdown(plan).trim(),
    '',
    `Base SHA: \`${baseSha}\``,
    `Branch: \`${branchName}\` (monotonic, zero force-push)`,
  ].join('\n');

  if (dryRun) {
    const tx = applyReleasePlanTransaction({
      repoRoot: root,
      plan,
      inventory,
      dryRun: true,
    });
    return {
      action: 'DRY_RUN_CREATE_PR',
      branch: branchName,
      plan,
      tx,
      pr_title: prTitle,
      pr_body: prBody,
      would_close_prs: openPrs.map((p) => p.number),
    };
  }

  if (!gitAvailable) {
    throw new Error(`Cannot create non-dry-run Release PR outside a git repository (${root})`);
  }

  const startBranch = runGit(root, ['rev-parse', '--abbrev-ref', 'HEAD']);
  const startRef = startBranch === 'HEAD' ? runGit(root, ['rev-parse', 'HEAD']) : startBranch;
  let createdLocalBranch = false;
  let pushed = false;

  try {
    // Strictly `-b` (never `-B`) so existing branch names can never be overwritten
    runGit(root, ['checkout', '-b', branchName, baseBranch]);
    createdLocalBranch = true;

    const tx = applyReleasePlanTransaction({
      repoRoot: root,
      plan,
      inventory,
      dryRun: false,
      githubReleases: fetchComponents,
    });

    const verified = verifyReleasePlan({ repoRoot: root, liveBaseline });
    if (!verified.valid || verified.plan_sha256 !== plan.plan_sha256) {
      throw new Error(
        `Post-transaction verifyReleasePlan failed (${verified.status}): ${verified.issues.map((i) => i.message).join('; ')}`,
      );
    }

    const touchedPaths = [...new Set([...tx.planned_writes, ...tx.planned_deletes])];
    runGit(root, ['add', '-A', '--', ...touchedPaths]);
    runGit(root, ['commit', '-m', `chore(plugins): release plugins (${plan.plan_id})`]);

    if (remote) {
      prClient?.checkBase?.();
      // Strictly plain `git push` (NEVER `--force` or `--force-with-lease`)
      runGit(root, ['push', '-u', remote, branchName]);
      pushed = true;
    }

    const createdPr = prClient
      ? prClient.createPr({
        branch: branchName,
        base: baseBranch,
        title: prTitle,
        body: prBody,
        plan_id: plan.plan_id,
        plan_sha256: plan.plan_sha256,
      })
      : { number: null, branch: branchName, base: baseBranch, title: prTitle, plan_id: plan.plan_id, plan_sha256: plan.plan_sha256 };

    const closedPrs = [];
    if (prClient) {
      for (const oldPr of openPrs) {
        prClient.closePr(
          oldPr.number,
          `Superseded by Release PR #${createdPr.number} (\`${branchName}\`, \`${plan.plan_id}\`).`,
        );
        closedPrs.push(oldPr.number);
      }
    }

    return {
      action: 'CREATED_PR',
      branch: branchName,
      pr: createdPr,
      plan,
      tx,
      closed_prs: closedPrs,
    };
  } catch (err) {
    if (createdLocalBranch && !pushed) {
      try {
        runGit(root, ['checkout', '--force', startRef]);
        runGit(root, ['branch', '-D', branchName]);
      } catch { /* best-effort local cleanup of unpushed failed branch */ }
    }
    throw err;
  } finally {
    try {
      const current = runGit(root, ['rev-parse', '--abbrev-ref', 'HEAD']);
      if (current !== startBranch) runGit(root, ['checkout', startRef]);
    } catch { /* ignore if already restored */ }
  }
}
