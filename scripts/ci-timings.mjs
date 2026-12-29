// Run from this checkout with an authenticated gh CLI. The window is inclusive
// and applies to CI creation. Look up the companion workflow by head separately
// so a delayed market check cannot fall outside the window.
import { execFileSync } from 'node:child_process';
import { fileURLToPath } from 'node:url';
import { parseArgs } from 'node:util';

function github(path) {
  return JSON.parse(execFileSync('gh', ['api', '--method', 'GET', 'repos/{owner}/{repo}/' + path], {
    encoding: 'utf8', maxBuffer: 16 * 1024 * 1024,
  }));
}

// GitHub often clears pull_requests on a run after merging. Resolve these
// against the current PR heads, skipping superseded commits on the same PR.
function pullLookup(api) {
  const heads = new Map();
  let page = 1;
  let oldest = Infinity;
  return run => {
    if (run.pull_requests?.length) return run.pull_requests[0].number;
    while (!heads.has(run.head_sha) && oldest >= Date.parse(run.created_at)) {
      const rows = api('pulls?state=all&sort=updated&direction=desc&per_page=100&page=' + page++);
      for (const pr of rows) heads.set(pr.head.sha, pr.number);
      oldest = rows.length < 100 ? -Infinity : Date.parse(rows.at(-1).updated_at);
    }
    return heads.get(run.head_sha);
  };
}

function* list(api, path, key) {
  const separator = path.includes('?') ? '&' : '?';
  for (let page = 1; ; page++) {
    const data = api(`${path}${separator}per_page=100&page=${page}`);
    const rows = data[key];
    if (!Array.isArray(rows) || !Number.isInteger(data.total_count)) throw new Error('Missing ' + key);
    yield* rows;
    if ((page - 1) * 100 + rows.length >= data.total_count) return;
    if (rows.length < 100 || page >= 10) throw new Error('Incomplete ' + key + ' listing. Narrow the date range.');
  }
}

function timing(api, run) {
  const path = `actions/runs/${run.id}/attempts/${run.run_attempt}/jobs`;
  const incomplete = run.conclusion === 'cancelled' || run.conclusion === 'failure';
  // A cancelled workflow or failed matrix can have timestamped placeholders
  // for jobs that never got a runner.
  const active = [...list(api, path, 'jobs')].filter(job => job.conclusion !== 'skipped'
    && (!incomplete || (job.started_at && (job.runner_id || job.steps?.length))));
  if (!active.length && !incomplete) throw new Error('No executed jobs in run ' + run.id);
  return active.map(job => {
    const start = Date.parse(job.started_at);
    const end = Date.parse(job.completed_at);
    if (!(end >= start)) throw new Error('Invalid job timestamps in run ' + run.id);
    // A partial rerun can include jobs inherited from an earlier attempt.
    const created = Date.parse(job.created_at);
    const queueSeconds = run.run_attempt === 1 && created <= start ? (start - created) / 1000 : null;
    const hit = job.steps?.find(step => step.name === 'Exact Cargo cache hit');
    return { name: job.name, created, start, end, queueSeconds, steps: job.steps ?? [], cargoCacheHit: hit ? hit.conclusion === 'success' : null };
  });
}

function stepSeconds(jobs, fields) {
  const result = {};
  for (const step of jobs.flatMap(job => job.steps)) {
    const field = fields.get(step.name);
    if (!field || step.conclusion !== 'success') continue;
    const elapsed = Date.parse(step.completed_at) - Date.parse(step.started_at);
    if (elapsed >= 0) result[field] = elapsed / 1000;
  }
  return result;
}

function marketTiming(ci, market) {
  if (!market.length) return null;
  const last = jobs => Math.max(...jobs.map(job => job.end));
  return {
    afterCiSeconds: Math.max(0, last(market) - last(ci)) / 1000,
    ...stepSeconds(market, new Map([
      ['Build agistack-host CLI and curated exporter', 'hostAndExporterSeconds'],
      ['Build agistack-host CLI', 'hostSeconds'],
      ['Build curated exporter', 'exporterSeconds'],
      ['Generate and verify static market index', 'indexSeconds'],
    ])),
  };
}

const rustSteps = new Map([
  ['Check plugin dependencies and repeatable exports before running Rust tests', 'combinedSeconds'],
  ['Compile workspace test binaries', 'compileSeconds'],
  ['Verify repeatable TypeScript exports', 'exportSeconds'],
  ['Verify repeatable TypeScript exports from workspace binaries', 'reusedExportSeconds'],
  ['Run Rust tests with nextest', 'nextestSeconds'],
  ['Run Rust documentation tests', 'docSeconds'],
]);

// Superseded heads can lose their PR association. Count by workflow run ID,
// without assuming why the run was cancelled or applying the success limit.
function cancelledCost(api, path) {
  const ids = new Set();
  let total = 0;
  let excludedReruns = 0;
  for (const run of list(api, path + '&status=cancelled', 'workflow_runs')) {
    if (run.conclusion !== 'cancelled' || ids.has(run.id)) continue;
    ids.add(run.id);
    // Partial retries can include jobs inherited from an earlier attempt.
    if (run.run_attempt > 1) {
      excludedReruns++;
      continue;
    }
    for (const job of timing(api, run)) total += job.end - job.start;
  }
  return { count: ids.size - excludedReruns, runnerMinutes: Number((total / 60000).toFixed(2)), excludedReruns };
}

function startDelay(run, jobs) {
  // Creation precedes the original attempt, so it cannot measure a rerun's queue.
  if (run?.run_attempt !== 1 || !run.created_at) return null;
  return (Math.min(...jobs.map(j => j.start)) - Date.parse(run.created_at)) / 1000;
}

function percentiles(values) {
  const sorted = values.toSorted((a, b) => a - b);
  const count = sorted.length;
  if (!count) return {};
  const p50 = (sorted[Math.floor((count - 1) / 2)] + sorted[Math.floor(count / 2)]) / 2;
  return { p50, p90: sorted[Math.ceil(0.9 * count) - 1] };
}

function summarize(samples) {
  if (!samples.length) return { count: 0 };
  return {
    count: samples.length,
    wallSeconds: percentiles(samples.map(s => s.wallSeconds)),
    runnerMinutes: percentiles(samples.map(s => s.runnerMinutes)),
  };
}

// Count overlapping jobs across revisions, including superseded heads. A partial
// rerun can repeat jobs from earlier attempts, so keep only completed first runs.
function contention(api, range) {
  const seen = new Set();
  const runs = { main: 0, pr: 0 };
  const excluded = {};
  const events = [];
  const delays = [];
  for (const run of list(api, 'actions/workflows/ci.yml/runs?created=' + encodeURIComponent(range), 'workflow_runs')) {
    const main = run.event === 'push' && run.head_branch === 'main';
    if ((!main && run.event !== 'pull_request') || seen.has(run.id)) continue;
    seen.add(run.id);
    if (run.run_attempt !== 1 || run.status !== 'completed' || !['success', 'failure'].includes(run.conclusion)) {
      const reason = run.run_attempt !== 1 ? 'rerun' : run.conclusion ?? run.status;
      excluded[reason] = (excluded[reason] ?? 0) + 1;
      continue;
    }
    const jobs = timing(api, run);
    if (!jobs.length) {
      excluded.no_jobs = (excluded.no_jobs ?? 0) + 1;
      continue;
    }
    const kind = main ? 'main' : 'pr';
    runs[kind]++;
    const delay = startDelay(run, jobs);
    if (main && Number.isFinite(delay) && delay >= 0) delays.push(delay);
    for (const job of jobs) {
      if (job.end > job.start) {
        events.push({ at: job.start, delta: 1, kind, id: run.id }, { at: job.end, delta: -1, kind, id: run.id });
      }
      if (!main && job.queueSeconds !== null) events.push({ at: job.created, delta: 0, wait: job.queueSeconds });
    }
  }

  const active = { main: new Map(), pr: new Map() };
  const runners = { main: 0, pr: 0 };
  const peakRunners = { ...runners, all: 0 };
  const peakRuns = { ...runners };
  const queues = { 0: [], 1: [], '2+': [] };
  // Half-open intervals: process completions, then starts, then queue observations.
  const order = event => event.delta === 0 ? 2 : event.delta;
  events.sort((a, b) => a.at - b.at || order(a) - order(b));
  for (const { kind, id, delta, wait } of events) {
    if (!delta) {
      queues[active.main.size >= 2 ? '2+' : active.main.size].push(wait);
      continue;
    }
    const count = (active[kind].get(id) ?? 0) + delta;
    if (count) active[kind].set(id, count);
    else active[kind].delete(id);
    runners[kind] += delta;
    peakRunners[kind] = Math.max(peakRunners[kind], runners[kind]);
    peakRunners.all = Math.max(peakRunners.all, runners.main + runners.pr);
    peakRuns[kind] = Math.max(peakRuns[kind], active[kind].size);
  }
  const distribution = values => ({ count: values.length, ...percentiles(values) });
  return {
    runs, excluded, peakRunners, peakRuns, mainStartDelaySeconds: distribution(delays),
    prQueueSecondsByActiveMainRuns: Object.fromEntries(Object.entries(queues).map(([key, values]) => [key, distribution(values)])),
  };
}

function utc(input, endOfDay = false) {
  if (input === undefined) return undefined;
  const iso = input.length === 10 ? input + (endOfDay ? 'T23:59:59Z' : 'T00:00:00Z') : input;
  const date = new Date(iso);
  if (date.getUTCMilliseconds() !== 0 || date.toISOString().replace('.000Z', 'Z') !== iso.replace('.000Z', 'Z')) {
    throw new Error('Expected a UTC date or timestamp, e.g. 2026-12-21T07:00:00Z');
  }
  return date.toISOString().replace('.000Z', 'Z');
}

function includeRun(run, excluded, firstAttempt) {
  const success = run.status === 'completed' && run.conclusion === 'success';
  if (success && (!firstAttempt || run.run_attempt === 1)) return true;
  const reason = success ? 'rerun' : run.conclusion ?? run.status;
  excluded[reason] = (excluded[reason] ?? 0) + 1;
  return false;
}

export function report(options, api = github) {
  const limit = Number(options.limit ?? 10);
  if (!Number.isSafeInteger(limit) || limit < 1) throw new Error('--limit must be a positive integer');
  const since = utc(options.since);
  const until = utc(options.until, true);
  if (options.cancelled && !(since && until)) throw new Error('--cancelled requires --since and --until');
  if (since && until && since > until) throw new Error('--since must precede --until');
  const range = since && until ? since + '..' + until : since ? '>=' + since : until && '<=' + until;
  if (options.contention) {
    if (!since || !until) throw new Error('--contention requires --since and --until');
    if (options.limit !== undefined || options.cancelled || options['first-attempt']) {
      throw new Error('--contention cannot be combined with PR sample filters');
    }
    return contention(api, range);
  }
  const created = range ? '&created=' + encodeURIComponent(range) : '';
  const ci = 'actions/workflows/ci.yml/runs?event=pull_request' + created;
  const market = 'actions/workflows/plugin-market-index.yml/runs?event=pull_request';
  const pullNumber = pullLookup(api);
  const samples = [];
  const excluded = { ci: {}, market: {} };
  const heads = new Set();
  const prs = new Set();
  // GitHub lists runs newest first. Mark the head before testing success so a
  // cancellation or failure cannot silently fall back to an older green run.
  for (const run of list(api, ci, 'workflow_runs')) {
    const pr = pullNumber(run);
    if (!pr || heads.has(run.head_sha) || prs.has(pr)) continue;
    heads.add(run.head_sha);
    prs.add(pr);
    if (!includeRun(run, excluded.ci, options['first-attempt'])) continue;
    const [companion] = list(api, market + '&head_sha=' + run.head_sha, 'workflow_runs');
    if (companion && !includeRun(companion, excluded.market, options['first-attempt'])) continue;
    const ciJobs = timing(api, run);
    const marketJobs = companion ? timing(api, companion) : [];
    const jobs = [...ciJobs, ...marketJobs];
    const span = Math.max(...jobs.map(j => j.end)) - Math.min(...jobs.map(j => j.start));
    const total = jobs.reduce((sum, j) => sum + j.end - j.start, 0);
    samples.push({
      pr, head: run.head_sha, ci: run.id, market: companion?.id ?? null,
      ciAttempt: run.run_attempt, marketAttempt: companion?.run_attempt ?? null,
      ciStartDelaySeconds: startDelay(run, ciJobs),
      marketStartDelaySeconds: startDelay(companion, marketJobs),
      rustTiming: stepSeconds(ciJobs, rustSteps),
      marketTiming: marketTiming(ciJobs, marketJobs),
      wallSeconds: span / 1000, runnerMinutes: Number((total / 60000).toFixed(2)),
      jobs: jobs.map(({ name, start, end, cargoCacheHit, queueSeconds }) => ({
        name, seconds: (end - start) / 1000, cargoCacheHit, queueSeconds,
      })),
    });
    if (samples.length === limit) break;
  }
  const result = {
    samples, excluded, all: summarize(samples),
    withMarket: summarize(samples.filter(s => s.market)),
    ciOnly: summarize(samples.filter(s => !s.market)),
  };
  if (options.cancelled) {
    result.cancelled = { ci: cancelledCost(api, ci), market: cancelledCost(api, market + created) };
  }
  return result;
}

if (process.argv[1] === fileURLToPath(import.meta.url)) {
  const { values } = parseArgs({ options: {
    since: { type: 'string' }, until: { type: 'string' }, limit: { type: 'string' },
    cancelled: { type: 'boolean' }, 'first-attempt': { type: 'boolean' }, contention: { type: 'boolean' }, help: { type: 'boolean' },
  } });
  if (values.help) {
    console.log('node scripts/ci-timings.mjs [--since UTC] [--until UTC] [--limit 10] [--first-attempt] [--cancelled]');
    console.log('node scripts/ci-timings.mjs --contention --since UTC --until UTC');
    console.log('--contention measures overlapping CI jobs in completed, non-retried main and PR runs (success or failure).');
    console.log('Elapsed time starts with the first job. Runner minutes sum executed jobs before billing adjustments.');
    console.log('--first-attempt excludes samples where CI or market checks were rerun.');
    console.log('--cancelled requires --since and --until. It counts first-attempt cancellations by workflow creation time, regardless of --limit.');
  } else {
    console.log(JSON.stringify(report(values), null, 2));
  }
}
