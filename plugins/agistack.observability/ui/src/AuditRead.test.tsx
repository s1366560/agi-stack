import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import { ObservabilityPanel } from './ObservabilityPanel';

afterEach(cleanup);
const row = (kind: string, rationale: string) => ({ id: '1', kind, rationale, verdict: 'done', created_at_ms: 100, latency_ms: 2 });
const snapshot = (audit: unknown[] = []) => ({
  summary: {
    kv_cache_hit_rate: 0.25, total_sessions: 1, total_turns: 2, cached_tokens: 1, cache_write_tokens: 1,
    prompt_tokens: 10, completion_tokens: 1, audit_events_count: 1
  }, audit, failed_stage: null, source_instance: 'source',
});
const filter = (name: string) => screen.getByRole('button', { name });

it('never reports zero or an empty audit before the first response, even with a slow optional capability', async () => {
  let complete!: (v: unknown) => void;
  const { sdk } = createTestUiSdk('agistack.observability', {
    fetch: () => new Promise(r => { complete = r; }),
    commands: { available: k => k === 'capabilities.status', execute: () => new Promise(() => { }) },
  });
  render(<ObservabilityPanel sdk={sdk} />);
  expect(screen.queryByTestId('kv-cache-rate')).toBeNull();
  expect(document.body).not.toHaveTextContent(/0 \/ 0|No audited decisions/);
  expect(screen.getByRole('status')).toHaveTextContent(/Loading.*All/i);
  await act(async () => complete(snapshot()));
  expect(await screen.findByText('25.0%')).toBeVisible();
  expect(screen.getByRole('status')).toHaveTextContent(/No audited decisions/);
});

it('keeps filters usable and never shows stale records, even after abort-insensitive replies', async () => {
  let older!: (v: unknown) => void;
  let newer!: (v: unknown) => void;
  const fetch = vi.fn().mockResolvedValueOnce(snapshot([row('workspace_switch', 'Previous record')]))
    .mockImplementationOnce(() => new Promise(resolve => { older = resolve; }))
    .mockImplementationOnce(() => new Promise(resolve => { newer = resolve; }));
  const { sdk } = createTestUiSdk('agistack.observability', { fetch });
  render(<ObservabilityPanel sdk={sdk} />);
  await screen.findByText('Previous record');
  const model = filter('Model Route');
  model.focus();
  fireEvent.click(model);
  expect(model).toHaveFocus();
  expect(model).toHaveAttribute('aria-pressed', 'true');
  expect(screen.queryByText('Previous record')).toBeNull();
  expect(screen.getByText('25.0%')).toBeVisible();
  expect(screen.getByRole('status')).toHaveTextContent(/Loading.*Model Route/);
  fireEvent.click(filter('Supervisor'));
  expect(model).toHaveAttribute('aria-pressed', 'false');
  expect(screen.getByRole('status')).toHaveTextContent(/Loading.*Supervisor/);
  await act(async () => newer(snapshot([row('supervisor_verdict', 'Confirmed verdict')])));
  await act(async () => older(snapshot([row('model_route', 'Stale model')])));
  expect(screen.getByText('Confirmed verdict')).toBeVisible();
  expect(screen.queryByText('Stale model')).toBeNull();
  expect(screen.getByRole('status')).toHaveTextContent(/Supervisor.*1/);
});

it('rejects mismatched or incomplete audits and retries exactly the selected filter', async () => {
  const fetch = vi.fn().mockResolvedValueOnce(snapshot())
    .mockResolvedValueOnce(snapshot([row('workspace_switch', 'Wrong kind')]))
    .mockResolvedValueOnce({ ...snapshot(), failed_stage: 'audit' })
    .mockResolvedValue(snapshot());
  const { sdk } = createTestUiSdk('agistack.observability', { fetch });
  render(<ObservabilityPanel sdk={sdk} />);
  await screen.findByText('25.0%');
  fireEvent.click(filter('Model Route'));
  expect(await screen.findByRole('alert')).toHaveTextContent(/Audit records/);
  expect(screen.queryByText('Wrong kind')).toBeNull();
  expect(screen.queryByText(/No audited decisions/)).toBeNull();
  expect(screen.getByText('25.0%')).toBeVisible();
  fireEvent.click(filter('Refresh'));
  await screen.findByRole('alert');
  fireEvent.click(filter('Refresh'));
  await screen.findByText(/No audited decisions/);
  expect(fetch.mock.calls.slice(1).map(([url]) => url)).toEqual(
    Array(3).fill('/summary?include_audit=true&limit=100&kind=model_route'));
});

it('clears audit and telemetry on revocation and discards a late report for an earlier grant', async () => {
  let older!: (v: unknown) => void;
  const fetch = vi.fn().mockResolvedValueOnce(snapshot([row('capability', 'Old access')]))
    .mockImplementationOnce(() => new Promise(resolve => { older = resolve; }))
    .mockRejectedValueOnce(Object.assign(Error('sensitive'), { status: 403 }));
  const host = createTestUiSdk('agistack.observability', { fetch, scope: { locale: 'zh-CN' } });
  render(<ObservabilityPanel sdk={host.sdk} />);
  await screen.findByText('Old access');
  fireEvent.click(filter('模型路由'));
  await act(async () => host.setScope({ capabilityGeneration: 1 }));
  await act(async () => older(snapshot([row('model_route', 'Late entry')])));
  expect(document.body).not.toHaveTextContent(/Old access|Late entry|sensitive|25.0%|暂无/);
  expect(screen.getByRole('alert')).toHaveTextContent(/无法访问/);
});

it('invalidates old content when only the storage project changes', async () => {
  let project = 'before';
  const { sdk } = createTestUiSdk('agistack.observability', {
    fetch: async () => {
      if (project === 'after') return new Promise(() => { });
      return snapshot([row('model_route', 'Old access')]);
    }
  });
  vi.spyOn(sdk.auth, 'getPrincipal').mockImplementation(() => ({
    tenant_id: 'tenant', user_id: 'user', email: '', role: 'member', auth_method: 'test',
    project_id: project, permissions: [],
  }));
  const view = render(<ObservabilityPanel sdk={sdk} />);
  await screen.findByText('Old access');
  project = 'after';
  view.rerender(<ObservabilityPanel sdk={sdk} />);
  expect(screen.queryByText('Old access')).toBeNull();
  expect(screen.queryByText('25.0%')).toBeNull();
});

it.each([401, 403])('discards confirmed and pending distill feedback when report access fails with %i', async status => {
  const denied = Object.assign(Error('private'), { status });
  const confirmed = { session_id: 's', memories_saved: 9, graph_edges_upserted: 4, latency_ms: 20 };
  const fetch = vi.fn().mockResolvedValueOnce(snapshot()).mockResolvedValueOnce(snapshot())
    .mockRejectedValueOnce(denied).mockImplementationOnce(() => new Promise((_, reject) => { rejectLoad = reject; }));
  let rejectLoad!: (reason: Error) => void;
  let finish!: (value: unknown) => void;
  const execute = vi.fn().mockResolvedValueOnce(confirmed)
    .mockImplementationOnce(() => new Promise(resolve => { finish = resolve; }));
  const { sdk } = createTestUiSdk('agistack.observability', {
    scope: { sessionId: 's' }, fetch,
    commands: { available: key => key === 'memory.distill', execute }
  });
  render(<ObservabilityPanel sdk={sdk} />);
  await screen.findByText('25.0%');
  fireEvent.click(filter('Distill Active Session'));
  await screen.findByTestId('distill-outcome');
  fireEvent.click(filter('Refresh'));
  await screen.findByRole('alert');
  expect(screen.queryByTestId('distill-outcome')).toBeNull();
  fireEvent.click(filter('Refresh'));
  fireEvent.click(filter('Distill Active Session'));
  expect(execute).toHaveBeenCalledTimes(2);
  await act(async () => rejectLoad(denied));
  await act(async () => finish(confirmed));
  expect(screen.queryByTestId('distill-outcome')).toBeNull();
  expect(fetch).toHaveBeenCalledTimes(4);
});

it('translates the filter and report without rerunning the query on language change', async () => {
  const fetch = vi.fn().mockResolvedValue(snapshot());
  const host = createTestUiSdk('agistack.observability', { fetch });
  render(<ObservabilityPanel sdk={host.sdk} />);
  await screen.findByText('25.0%');
  fireEvent.click(filter('Model Route'));
  await screen.findByText(/No audited decisions/);
  await act(async () => host.setScope({ locale: 'zh-CN' }));
  expect(filter('模型路由')).toHaveAttribute('aria-pressed', 'true');
  expect(screen.getByRole('status')).toHaveTextContent('模型路由 · 当前筛选条件下暂无已记录的审计决策。');
  expect(fetch).toHaveBeenCalledTimes(2);
});

it.each([
  ['en', 'Distill Active Session', 'Session details', /current model.*this session.*memories.*knowledge graph.*audit/i,
    'Select a session before extracting memories.'],
  ['zh-CN', '提炼当前会话', '会话详情', /当前模型.*当前会话.*记忆.*知识图谱.*审计记录/,
    '请先选择会话，才能提炼记忆。'],
] as const)('describes the effect without exposing IDs or tool names until requested in %s',
  async (locale, action, details, description, missing) => {
    const execute = vi.fn();
    const host = createTestUiSdk('agistack.observability', {
      scope: { locale, sessionId: 'sess-private' }, fetch: async () => snapshot(),
      commands: { available: key => key === 'memory.distill', execute },
    });
    render(<ObservabilityPanel sdk={host.sdk} />);
    await screen.findByText('25.0%');
    expect(filter(action)).toHaveAccessibleDescription(description);
    expect(document.body).not.toHaveTextContent(/memory_save|graph_upsert|skip_distillation/);
    const toggle = screen.getByText(details);
    const identifier = screen.getByText('sess-private');
    expect(identifier).not.toBeVisible();
    fireEvent.click(toggle);
    expect(identifier).toBeVisible();
    await act(async () => host.setScope({ sessionId: 'sess-new' }));
    expect(screen.queryByText('sess-private')).toBeNull();
    expect(screen.getByText('sess-new')).not.toBeVisible();
    await act(async () => host.setScope({ sessionId: null }));
    expect(screen.queryByText(details)).toBeNull();
    expect(filter(action)).toBeDisabled();
    expect(filter(action)).toHaveAccessibleDescription(missing);
    expect(execute).not.toHaveBeenCalled();
  });

it('opens a review for the same session without submitting and restores the audit filter after a return', async()=>{
  const execute=vi.fn().mockResolvedValue(undefined);
  const host=createTestUiSdk('agistack.observability',{
    fetch:async()=>snapshot(), commands:{available:key=>key==='memory.review',execute},
    scope:{sessionId:'s',memoryReview:{phase:'idle',canReview:true}},
  });
  const view=render(<ObservabilityPanel sdk={host.sdk}/>);
  await screen.findByText('25.0%');
  fireEvent.click(filter('Model Route'));
  await screen.findByText(/No audited decisions/);
  fireEvent.click(filter('Review in memory'));
  expect(execute.mock.calls).toEqual([['memory.review',{sessionId:'s',filter:'model_route'}]]);
  view.unmount();
  host.setScope({memoryReview:{phase:'pending',canReview:true,filter:'model_route'}});
  render(<ObservabilityPanel sdk={host.sdk}/>);
  await screen.findByText('Distilling...');
  expect(filter('Model Route')).toHaveAttribute('aria-pressed','true');
  expect(screen.queryByText('Distill Active Session')).toBeNull();
  await act(async()=>host.setScope({memoryReview:{phase:'idle',canReview:false}}));
  expect(screen.queryByText('Review in memory')).toBeNull();
  expect(filter('Model Route')).toBeEnabled();
  expect(execute).toHaveBeenCalledTimes(1);
});
