import assert from 'node:assert/strict';
import test from 'node:test';
import { report } from './ci-timings.mjs';

function run(id, head = String(id), conclusion = 'success') {
  return { id, head_sha: head, run_attempt: 1, status: 'completed', conclusion, pull_requests: [{number:id}] };
}

const time = minute => new Date(minute * 60_000).toISOString();
const job = (start, end) => ({ started_at: time(start), completed_at: time(end), conclusion: 'success' });
const runs = workflow_runs => ({ workflow_runs, total_count: workflow_runs.length });
const jobs = (...jobs) => ({ jobs, total_count: jobs.length });

test('pairs the latest market run and CI attempt, summing parallel jobs but measuring elapsed time once', () => {
  const calls = [];
  const output = report({}, path => {
    calls.push(path);
    if (path.includes('ci.yml')) return runs([{ ...run(4), run_attempt: 2 }, run(3), run(2, '4')]);
    if (path.includes('head_sha=4')) return runs([run(7, '4'), run(6, '4', 'failure')]);
    if (path.includes('head_sha=3')) return runs([]);
    if (path.includes('/4/attempts/2/jobs')) return jobs(job(1, 6), job(2, 5));
    if (path.includes('/7/attempts/1/jobs')) return jobs(job(5, 8), { conclusion: 'skipped' });
    if (path.includes('/3/attempts/1/jobs')) return jobs(job(1, 4));
    assert.fail(path);
  });
  assert.equal(calls.length, 6);
  assert.equal('cancelled' in output, false);
  assert.deepEqual(output.samples.map(s => [s.ci, s.market, s.wallSeconds, s.runnerMinutes]), [
    [4, 7, 420, 11], [3, null, 180, 3],
  ]);
  assert.deepEqual(output.all.wallSeconds, { p50: 300, p90: 420 });
  assert.deepEqual(output.all.runnerMinutes, { p50: 7, p90: 11 });
  assert.equal(output.withMarket.count, 1);
  assert.equal(output.ciOnly.count, 1);
});

test('first-attempt comparison excludes retries in either workflow without falling back to an older push', () => {
  const output = report({ 'first-attempt': true, limit: 1 }, path => {
    if (path.includes('ci.yml')) return runs([
      { ...run(4), run_attempt: 2 }, { ...run(3), pull_requests: [{ number: 4 }] }, run(2), run(1),
    ]);
    if (path.includes('head_sha=2')) return runs([{ ...run(5), run_attempt: 2 }]);
    if (path.includes('head_sha=1')) return runs([]);
    if (path.includes('/1/attempts/1/jobs')) return jobs(job(0, 1));
    assert.fail(path);
  });
  assert.deepEqual(output.samples.map(s => s.pr), [1]);
  assert.deepEqual(output.excluded, { ci: { rerun: 1 }, market: { rerun: 1 } });
});

test('filters by CI creation, discards stale heads and excludes pending or failed workflows', () => {
  const output = report({ since: time(1), until: time(5), limit: '1' }, path => {
    if (path.includes('ci.yml')) {
      assert.match(decodeURIComponent(path), /created=1970-01-01T00:01:00Z\.\.1970-01-01T00:05:00Z/);
      const pull_requests = [{ number: 12 }];
      return runs([{...run(6, '6', 'cancelled'), pull_requests}, {...run(5), pull_requests},
        run(4), run(3), run(2), run(1)]);
    }
    if (path.includes('head_sha=4')) return runs([run(8, '4', 'failure'), run(7, '4')]);
    if (path.includes('head_sha=3')) return runs([{ ...run(9, '3'), status: 'queued', conclusion: null }]);
    if (path.includes('head_sha=2')) return runs([]);
    if (path.includes('/2/attempts/1/jobs')) return jobs(job(1, 2));
    assert.fail(path);
  });
  assert.deepEqual(output.samples.map(s => s.ci), [2]);
  assert.equal(output.withMarket.count, 0);
  assert.deepEqual(output.excluded, {ci:{cancelled:1}, market:{failure:1, queued:1}});
});

test('missing job data and invalid stage boundaries fail visibly', () => {
  for (const data of [jobs(), jobs({ conclusion: 'skipped' }), jobs({ ...job(0, 1), completed_at: null })]) {
    assert.throws(() => report({}, path => {
      if (path.includes('ci.yml')) return runs([run(1)]);
      if (path.includes('head_sha=1')) return runs([]);
      return data;
    }), /jobs|timestamp/i);
  }
  const noApi = () => assert.fail('Unexpected API call');
  assert.throws(() => report({ since: time(2), until: time(1) }, noApi), /since/i);
  assert.throws(() => report({ since: '2026-02-30' }, noApi), /UTC/i);
  assert.throws(() => report({ limit: '0' }, noApi), /limit/i);
  assert.throws(() => report({}, () => ({total_count: 2, workflow_runs: []})), /incomplete/i);
});

test('uses whole UTC calendar days and reads the next page after cancelled runs', () => {
  const output = report({ since: '2026-12-21', until: '2026-12-21' }, path => {
    if (path.includes('ci.yml')) {
      assert.match(decodeURIComponent(path), /created=2026-12-21T00:00:00Z\.\.2026-12-21T23:59:59Z/);
      if (path.endsWith('page=1')) {
        return { total_count: 101, workflow_runs: Array.from({length: 100}, (_, i) => run(i, String(i), 'cancelled')) };
      }
      assert.ok(path.endsWith('page=2'));
      return { total_count: 101, workflow_runs: [run(100)] };
    }
    if (path.includes('head_sha=100')) return runs([]);
    if (path.includes('/100/attempts/1/jobs')) return jobs(job(1, 2));
    assert.fail(path);
  });
  assert.equal(output.all.count, 1);
});

test('reports start delay and cache matches without downloading logs', () => {
  const output = report({}, path => {
    if (path.includes('ci.yml')) return runs([{ ...run(1), created_at: time(1) }]);
    if (path.includes('head_sha=1')) return runs([]);
    if (path.includes('/1/attempts/1/jobs')) {
      return jobs(
        {...job(2, 4), name:'Warm', steps:[{name:'Exact Cargo cache hit', conclusion:'success'}]},
        {...job(3, 5), name:'Cold', steps:[{name:'Exact Cargo cache hit', conclusion:'skipped'}]},
        {...job(6, 7), name:'Gate'},
      );
    }
    assert.fail(path);
  });
  assert.equal(output.samples[0].ciStartDelaySeconds, 60);
  assert.deepEqual(output.samples[0].jobs.map(j => [j.name, j.seconds, j.cargoCacheHit]), [
    ['Warm', 120, true], ['Cold', 120, false], ['Gate', 60, null],
  ]);
});

test('measures each job queue from its own creation and omits unreliable or rerun delays', () => {
  const output = report({}, path => {
    if (path.includes('ci.yml')) return runs([{ ...run(1), created_at: time(0) }]);
    if (path.includes('head_sha=1')) return runs([{ ...run(2, '1'), run_attempt: 2 }]);
    if (path.includes('/1/attempts/1/jobs')) return jobs(
      { ...job(1, 2), created_at: time(1) },
      { ...job(5, 6), created_at: time(2) },
      job(5, 6),
      { ...job(5, 6), created_at: 'invalid' },
      { ...job(5, 6), created_at: time(7) },
    );
    if (path.includes('/2/attempts/2/jobs')) return jobs({ ...job(7, 8), created_at: time(3) });
    assert.fail(path);
  });
  const [sample] = output.samples;
  assert.deepEqual(sample.jobs.map(j => j.queueSeconds), [0, 180, null, null, null, null]);
  assert.equal(sample.ciStartDelaySeconds, 60);
  assert.equal(sample.wallSeconds, 420);
  assert.equal(sample.runnerMinutes, 6);
});

test('reports Rust step times when present without attributing skipped stages to scoped runs', () => {
  const output = report({}, path => {
    if (path.includes('ci.yml')) return runs([run(2), run(1)]);
    if (path.includes('head_sha=')) return runs([]);
    if (path.includes('/2/attempts/')) return jobs({ ...job(0, 12), steps: [
      { name: 'Compile workspace test binaries', ...job(1, 7) },
      { name: 'Verify repeatable TypeScript exports', conclusion: 'skipped' },
      { name: 'Verify repeatable TypeScript exports from workspace binaries', ...job(7, 8) },
      { name: 'Run Rust tests with nextest', ...job(8, 11) },
      { name: 'Run Rust documentation tests', ...job(11, 12) },
    ] });
    return jobs({ ...job(0, 6), steps: [
      { name: 'Compile workspace test binaries', conclusion: 'skipped' },
      { name: 'Run Rust tests with nextest', ...job(1, 6) },
    ] });
  });
  assert.deepEqual(output.samples.map(s => s.rustTiming), [
    { compileSeconds: 360, reusedExportSeconds: 60, nextestSeconds: 180, docSeconds: 60 },
    { nextestSeconds: 300 },
  ]);
});

test('resolves merged PRs by their final head even when GitHub omits the run association', () => {
  const output = report({}, path => {
    if (path.includes('ci.yml')) return runs([4, 3, 2].map(id => ({
      ...run(id), created_at: time(id), pull_requests: [],
    })));
    if (path.startsWith('pulls?')) return [
      {number: 12, head: {sha: '4'}, updated_at: time(6)},
      {number: 11, head: {sha: '2'}, updated_at: time(5)},
    ];
    if (path.includes('head_sha=3')) assert.fail('superseded PR head');
    if (path.includes('head_sha=')) return runs([]);
    if (path.endsWith('jobs?per_page=100&page=1')) return jobs(job(5, 8));
    assert.fail(path);
  });
  assert.deepEqual(output.samples.map(s => s.pr), [12, 11]);
});

test('cancelled cost requires a bounded window before making requests', () => {
  for (const bounds of [{}, { since: time(1) }, { until: time(2) }]) {
    assert.throws(() => report({ cancelled: true, ...bounds }, path => assert.fail(path)),
      /--since.*--until/);
  }
});

test('counts cancelled runs by workflow independently of the sample limit and PR head lookup', () => {
  const old = { ...run(3, 'old', 'cancelled'), pull_requests: [] };
  const output = report({ since: time(1), until: time(9), limit: 1, cancelled: true }, path => {
    if (path.includes('status=cancelled')) {
      assert.match(path, /event=pull_request/);
      assert.match(decodeURIComponent(path), /created=1970-01-01T00:01:00Z\.\.1970-01-01T00:09:00Z/);
      if (path.includes('ci.yml')) return runs([run(4), old, old, run(2, 'old', 'cancelled')]);
      if (path.includes('plugin-market-index.yml')) {
        return runs([{ ...old, id: 6, run_attempt: 2 }, { ...old, id: 5 }]);
      }
    }
    if (path.includes('ci.yml')) return runs([run(4), old]);
    if (path.includes('head_sha=4')) return runs([]);
    if (path.includes('/4/attempts/1/jobs')) return jobs(job(2, 5));
    if (path.includes('/3/attempts/1/jobs')) return jobs(
      { ...job(1, 4), runner_id: 12 },
      { ...job(2, 3), steps: [{}], conclusion: 'cancelled' },
      { ...job(3, 5), steps: [{}], conclusion: 'skipped' },
      { started_at: null, steps: [], conclusion: 'cancelled' },
      { ...job(5, 4), steps: [], runner_id: null, conclusion: 'cancelled' },
    );
    if (path.includes('/2/attempts/1/jobs')) return jobs();
    if (path.includes('/5/attempts/1/jobs')) return jobs({ ...job(4, 6), steps: [{}] });
    assert.fail(path);
  });
  assert.equal(output.all.count, 1);
  assert.equal(output.all.runnerMinutes.p50, 3);
  assert.deepEqual(output.cancelled, {
    ci: { count: 2, runnerMinutes: 4, excludedReruns: 0 },
    market: { count: 1, runnerMinutes: 2, excludedReruns: 1 },
  });
});

test('isolates market time beyond CI and separates legacy builds from read-only checks', () => {
  const step = (name, start, end) => ({ name, ...job(start, end) });
  const output = report({}, path => {
    if (path.includes('ci.yml')) return runs([run(3), run(2), run(1)]);
    if (path.includes('head_sha=3')) return runs([run(5)]);
    if (path.includes('head_sha=2')) return runs([run(4)]);
    if (path.includes('head_sha=1')) return runs([]);
    if (path.includes('/5/attempts/')) return jobs({ ...job(3, 12), steps: [
      { name: 'Exact Cargo cache hit', conclusion: 'success' },
      step('Build agistack-host CLI', 3, 5),
      { name: 'Build curated exporter', conclusion: 'skipped' },
      step('Generate and verify static market index', 6, 12),
    ] });
    if (path.includes('/4/attempts/')) return jobs({ ...job(3, 9), steps: [
      step('Build agistack-host CLI and curated exporter', 3, 8),
      step('Generate and verify static market index', 8, 9),
    ] });
    if (path.includes('/attempts/')) return jobs(job(1, 10), job(2, 6));
    assert.fail(path);
  });
  const [current, legacy, ciOnly] = output.samples;
  assert.deepEqual(current.marketTiming, { afterCiSeconds: 120, hostSeconds: 120, indexSeconds: 360 });
  assert.equal(current.jobs.at(-1).cargoCacheHit, true);
  assert.deepEqual(legacy.marketTiming, { afterCiSeconds: 0, hostAndExporterSeconds: 300, indexSeconds: 60 });
  assert.equal(ciOnly.marketTiming, null);
});

test('contention counts active main runs once per push and measures PR queues at job creation', () => {
  const push = id => ({ ...run(id), event: 'push', head_branch: 'main', created_at: time(0) });
  const pr = id => ({ ...run(id), event: 'pull_request', created_at: time(0) });
  const queued = (created, start, end) => ({ ...job(start, end), created_at: time(created) });
  const result = report({ contention: true, since: time(0), until: time(12) }, path => {
    if (path.includes('ci.yml')) {
      assert.match(decodeURIComponent(path), /runs\?created=1970-01-01T00:00:00Z\.\.1970-01-01T00:12:00Z/);
      return runs([push(1), { ...push(2), conclusion: 'failure' }, pr(3), pr(4), pr(4),
        { ...push(5), head_branch: 'other' }, { ...push(6), event: 'workflow_dispatch' },
        { ...pr(7), run_attempt: 2 }, { ...pr(8), conclusion: 'cancelled' },
        { ...pr(9), status: 'in_progress', conclusion: null }]);
    }
    if (path.includes('/1/attempts/1/jobs')) return jobs(job(1, 4), job(2, 5), { conclusion: 'skipped' });
    if (path.includes('/2/attempts/1/jobs')) return jobs(
      { ...job(3, 4), runner_id: 2 }, { ...job(5, 7), runner_id: 3, conclusion: 'failure' },
    );
    if (path.includes('/3/attempts/1/jobs')) return jobs(queued(0, 1, 6), queued(2, 4, 6), queued(3, 6, 8));
    if (path.includes('/4/attempts/1/jobs')) return jobs(queued(4, 4, 5), queued(5, 6, 8), job(7, 8));
    assert.fail(path);
  });
  assert.deepEqual(result.runs, { main: 2, pr: 2 });
  assert.deepEqual(result.excluded, { rerun: 1, cancelled: 1, in_progress: 1 });
  assert.deepEqual(result.peakRunners, { main: 3, pr: 3, all: 4 });
  assert.deepEqual(result.peakRuns, { main: 2, pr: 2 });
  assert.deepEqual(result.mainStartDelaySeconds, { count: 2, p50: 120, p90: 180 });
  assert.deepEqual(result.prQueueSecondsByActiveMainRuns, {
    0: { count: 1, p50: 60, p90: 60 },
    1: { count: 3, p50: 60, p90: 120 },
    '2+': { count: 1, p50: 180, p90: 180 },
  });
});

test('contention requires a bounded window, excludes retries and handles empty samples', () => {
  const noApi = () => assert.fail('Unexpected API call');
  assert.throws(() => report({ contention: true }, noApi), /--since and --until/);
  const options = { contention: true, since: time(0), until: time(1) };
  for (const flag of ['limit', 'cancelled', 'first-attempt']) {
    assert.throws(() => report({ ...options, [flag]: 1 }, noApi), /--contention/);
  }
  const empty = report(options, () => runs([]));
  assert.deepEqual(empty.mainStartDelaySeconds, { count: 0 });
  assert.deepEqual(empty.prQueueSecondsByActiveMainRuns[0], { count: 0 });
  assert.equal(empty.peakRunners.all, 0);
});

test('failed matrix placeholders and unavailable main delays do not inflate contention', () => {
  const options = { contention: true, since: time(0), until: time(12) };
  const push = id => ({ ...run(id, String(id), 'failure'), event: 'push', head_branch: 'main' });
  const result = report(options, path => {
    if (path.includes('ci.yml')) return runs([push(1), { ...push(2), created_at: time(4) }, push(3)]);
    if (path.includes('/3/attempts/1/jobs')) return jobs();
    return jobs(
      { ...job(2, 3), conclusion: 'failure', runner_id: 1 },
      { ...job(1, 6), conclusion: 'cancelled', runner_id: null, steps: [] },
      { conclusion: 'cancelled', started_at: null, runner_id: null, steps: [] },
    );
  });
  assert.equal(result.peakRunners.main, 2);
  assert.equal(result.excluded.no_jobs, 1);
  assert.deepEqual(result.mainStartDelaySeconds, { count: 0 });
});
