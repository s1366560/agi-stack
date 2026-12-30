import '@testing-library/jest-dom/vitest';
import { act, cleanup, fireEvent, render, screen, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { memoryTestSdk as createTestUiSdk } from './memoryTestSdk';
import { MemoryGraphPanel } from './MemoryGraphPanel';

afterEach(cleanup);
const item = (title: string) => ({ id: 'm', title, tags: [], content: 'notes' });
const graph = { nodes: [{ uuid: 'a', name: 'Project A', entity_type: 'Project' }], edges: [] };
const failure = (status: number) => Object.assign(Error('private diagnostic'), { status });
const list = () => within(screen.getByRole('region', { name: 'Memories' }));
const search = (value: string) => {
  const input = screen.getByRole('searchbox');
  fireEvent.change(input, { target: { value } });
  fireEvent.keyDown(input, { key: 'Enter' });
};

it('renders memory before graph, searches only memory, and recovers the graph with one GET', async () => {
  let fail!: (err: Error) => void;
  const pending = new Promise((_, reject) => { fail = reject; });
  let online = false;
  const fetch = vi.fn(async (path: string) => {
    if (path.startsWith('/graph')) return online ? graph : pending;
    return [item(path.includes('q=latest') ? 'Latest' : 'Initial')];
  });
  const { sdk } = createTestUiSdk('agistack.memory-graph', { fetch });
  render(<MemoryGraphPanel sdk={sdk} />);
  expect(await screen.findByText('Initial')).toBeVisible();
  fireEvent.click(screen.getByRole('button', {name:'Knowledge Graph'}));
  const panel = within(screen.getByRole('region', { name: 'Knowledge Graph' }));
  expect(panel.getByRole('status')).toHaveTextContent(/Loading/);
  expect(panel.queryByText(/0 nodes|No graph entities/)).toBeNull();
  await act(async () => fail(failure(503)));
  expect(panel.getByRole('alert')).toHaveTextContent(/graph/i);
  search('latest');
  expect(await screen.findByText('Latest')).toBeVisible();
  expect(fetch.mock.calls.filter(([p]) => p.startsWith('/graph'))).toHaveLength(1);
  expect(document.body).not.toHaveTextContent('private diagnostic');
  online = true;
  fetch.mockClear();
  fireEvent.click(panel.getByRole('button', { name: 'Retry graph' }));
  await screen.findByText('Project A');
  expect(screen.getByText('Latest')).toBeVisible();
  expect(fetch.mock.calls.map(([path]) => path)).toEqual(['/graph']);
});

it('does not submit IME composition or display a delayed result from a different query', async () => {
  let finish!: (result: unknown) => void;
  const fetch = vi.fn(async (path: string) => {
    if (path.startsWith('/graph')) return graph;
    if (path.includes('q=old')) return new Promise(r => { finish = r; });
    return [item(path.includes('q=new') ? 'New hit' : 'First result')];
  });
  const { sdk } = createTestUiSdk('agistack.memory-graph', { fetch });
  render(<MemoryGraphPanel sdk={sdk} />);
  await screen.findByText('First result');
  fireEvent.click(screen.getByRole('button', {name:'Knowledge Graph'}));
  fireEvent.keyDown(screen.getByRole('searchbox'), { key: 'Enter', isComposing: true });
  expect(fetch).toHaveBeenCalledTimes(2);
  search('old');
  expect(list().getByRole('status')).toHaveTextContent(/Searching/);
  expect(screen.queryByText('First result')).toBeNull();
  search('new');
  await screen.findByText('New hit');
  await act(async () => finish([item('Old hit')]));
  expect(document.body).not.toHaveTextContent('Old hit');
  expect(screen.getByText('New hit')).toBeVisible();
  expect(screen.getByText('Project A')).toBeVisible();
});

it.each([401, 403])('clears both shared read views, a pending delete and any late sibling on %i', async status => {
  let reject!: (e: Error) => void;
  let complete!: (v: unknown) => void;
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (init?.method === 'POST') return { skipped: true };
    if (path.startsWith('/graph')) return new Promise((_, fail) => { reject = fail; });
    if (path.includes('q=next')) return new Promise(r => { complete = r; });
    return [item('Visible to member')];
  });
  const { sdk } = createTestUiSdk('agistack.memory-graph', { fetch });
  render(<MemoryGraphPanel sdk={sdk} />);
  fireEvent.click(screen.getByRole('button', {name:'Knowledge Graph'}));
  fireEvent.click(await screen.findByRole('button', { name: 'Delete memory Visible to member' }));
  expect(screen.getByText('Delete memory?')).toBeVisible();
  await act(async () => reject(failure(status)));
  expect(screen.queryByText('Delete memory?')).toBeNull();
  expect(document.body).not.toHaveTextContent('Visible to member');
  expect(fetch.mock.calls.every(([, init]) => !init?.method)).toBe(true);
  fireEvent.click(screen.getByRole('button', { name: 'Refresh' }));
  await screen.findByText('Visible to member');
  search('next');
  await act(async () => reject(failure(status)));
  await act(async () => complete([item('stale sibling')]));
  expect(document.body).not.toHaveTextContent(/Visible to member|stale sibling|private diagnostic/);
});

it('drops cached data immediately on permission change, then respects independent read failures', async () => {
  let revoked = false;
  const host = createTestUiSdk('agistack.memory-graph', {
    fetch: async path => {
      if (revoked) throw failure(path.startsWith('/graph') ? 403 : 503);
      return path.startsWith('/graph') ? graph : [item('Member note')];
    }
  });
  render(<MemoryGraphPanel sdk={host.sdk} />);
  fireEvent.click(screen.getByRole('button', {name:'Knowledge Graph'}));
  await screen.findByText('Member note');
  await screen.findByText('Project A');
  revoked = true;
  await act(async () => host.setScope({ capabilityGeneration: 1 }));
  expect(document.body).not.toHaveTextContent(/Member note|Project A/);
  expect(screen.getByRole('alert')).toHaveTextContent(/Access/);
});

it('ignores a successful write returned after a shared read denial', async () => {
  let complete!: (value: unknown) => void;
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (init?.method === 'POST') return new Promise(resolve => { complete = resolve; });
    if (path.includes('q=denied')) throw failure(403);
    return path.startsWith('/graph') ? graph : [item('Before denial')];
  });
  const { sdk } = createTestUiSdk('agistack.memory-graph', { fetch });
  render(<MemoryGraphPanel sdk={sdk} />);
  await screen.findByText('Before denial');
  fireEvent.click(screen.getByRole('button', {name:'New memory'}));
  fireEvent.change(screen.getByLabelText('Title'), { target: { value: 'Fresh' } });
  fireEvent.change(screen.getByLabelText('Memory content...'), { target: { value: 'New content' } });
  fireEvent.click(screen.getByRole('button', { name: 'Save' }));
  search('denied');
  expect(await screen.findByRole('alert')).toHaveTextContent('Access');
  await act(async () => complete({ index_status: 'ok' }));
  expect(document.body).not.toHaveTextContent(/Before denial|saved|Project A/);
  expect(fetch).toHaveBeenCalledTimes(3);
});

it('never replays distillation while verifying uncertain results and retrying the graph', async () => {
  let offline = false;
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (init?.method === 'POST') throw failure(503);
    if (path.startsWith('/graph') && offline) throw failure(503);
    return path.startsWith('/graph') ? graph : [item('Note')];
  });
  const { sdk } = createTestUiSdk('agistack.memory-graph', { fetch, scope: { sessionId: 'here' } });
  render(<MemoryGraphPanel sdk={sdk} />);
  fireEvent.click(screen.getByRole('button', {name:'Knowledge Graph'}));
  await screen.findByText('Project A');
  fireEvent.click(screen.getByRole('button', {name:'Review session'}));
  const distill = screen.getByRole('button', { name: 'Distill Active Session' });
  fireEvent.click(distill);
  offline = true;
  fireEvent.click(await screen.findByRole('button', { name: 'Refresh' }));
  const retry = await screen.findByRole('button', { name: 'Retry graph' });
  expect(distill).toBeDisabled();
  offline = false;
  fireEvent.click(retry);
  await screen.findByText('Project A');
  expect(distill).toBeEnabled();
  expect(fetch.mock.calls.map(([path]) => path)).toEqual(
    ['/memories', '/graph', '/distill/here', '/memories', '/graph', '/graph']);
});

it('invalidates old content when only the storage project changes', async () => {
  let project = 'before';
  const { sdk } = createTestUiSdk('agistack.memory-graph', {
    fetch: async path => {
      if (project === 'after') return new Promise(() => { });
      return path.startsWith('/graph') ? {...graph, project_id: 'tenant'} : [{ ...item('Old access'), project_id: 'tenant' }];
    }
  });
  vi.spyOn(sdk.auth, 'getPrincipal').mockImplementation(() => ({
    tenant_id: 'tenant', user_id: 'user', email: '', role: 'member', auth_method: 'test',
    project_id: project, permissions: [],
  }));
  const view = render(<MemoryGraphPanel sdk={sdk} />);
  fireEvent.click(screen.getByRole('button', {name:'Knowledge Graph'}));
  await screen.findByText('Old access');
  project = 'after';
  view.rerender(<MemoryGraphPanel sdk={sdk} />);
  expect(screen.queryByText('Old access')).toBeNull();
  expect(screen.queryByText('Project A')).toBeNull();
});

it('keeps the submitted search separate from unsubmitted edits across locale and grant changes', async () => {
  const fetch = vi.fn(async (path: string) => {
    if (path.startsWith('/graph')) return graph;
    return [item(path.includes('q=active') ? 'Matched memory' : 'All notes')];
  });
  const host = createTestUiSdk('agistack.memory-graph', { fetch });
  render(<MemoryGraphPanel sdk={host.sdk} />);
  await screen.findByText('All notes');
  search('active');
  await screen.findByText('Matched memory');
  fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'editing' } });
  fetch.mockClear();
  await act(async () => host.setScope({ locale: 'zh-CN' }));
  expect(fetch).not.toHaveBeenCalled();
  await act(async () => host.setScope({ capabilityGeneration: 7 }));
  expect(screen.getByRole('searchbox')).toHaveValue('editing');
  expect(screen.getByText('Matched memory')).toBeVisible();
  expect(fetch.mock.calls.map(([path]) => path)).toEqual(['/memories?q=active']);
  await act(async () => host.setScope({ sessionId: 'different' }));
  expect(screen.getByRole('searchbox')).toHaveValue('');
  expect(screen.getByText('All notes')).toBeVisible();
});

it('restores only editable memory fields after reauthorization, never writes on reload or leaks on denial', async () => {
  const stored = new Map<string,{draft:string; edit?:{revision:string}}>();
  const fetch = vi.fn(async (path:string, init?:RequestInit) => {
    if (path.includes('q=deny')) throw failure(403);
    if (init?.method === 'POST') return {index_status:'ok'};
    return path.startsWith('/graph') ? graph : [item('Read granted')];
  });
  const host = createTestUiSdk('agistack.memory-graph',{fetch, scope:{sessionId:'one'}});
  const sdk = {...host.sdk, drafts:{open:(scope:string) => ({
    load: async () => ({operations:[],draft:'',...stored.get(scope)}),
    saveDraft: async (draft:string, edit?:{revision:string}) => {stored.set(scope,{draft,edit});},
    clearDraft: async (revision:string) => {if (stored.get(scope)?.edit?.revision===revision) stored.delete(scope);},
  })}};
  const view=render(<MemoryGraphPanel sdk={sdk}/>);
  await screen.findByText('Read granted');
  fireEvent.click(screen.getByRole('button', {name:'New memory'}));
  fireEvent.change(screen.getByLabelText('Title'), {target:{value:'Private title'}});
  fireEvent.change(screen.getByLabelText('Memory content...'), {target:{value:'Unsaved note'}});
  view.unmount();
  render(<MemoryGraphPanel sdk={sdk}/>);
  await screen.findByDisplayValue('Unsaved note');
  expect(screen.getByLabelText('Title')).toHaveValue('Private title');
  await act(async () => host.setScope({sessionId:'two'}));
  expect(screen.queryByLabelText('Title')).toBeNull();
  await act(async () => host.setScope({sessionId:'one'}));
  await screen.findByDisplayValue('Unsaved note');
  search('deny');
  await screen.findByRole('alert');
  expect(screen.queryByLabelText('Title')).toBeNull();
  expect(screen.queryByLabelText('Memory content...')).toBeNull();
  expect(fetch.mock.calls.filter(([,init])=>init?.method==='POST')).toHaveLength(0);
  cleanup();
  render(<MemoryGraphPanel sdk={sdk}/>);
  await screen.findByDisplayValue('Unsaved note');
  fireEvent.click(screen.getByRole('button',{name:'Save'}));
  await screen.findByText('Memory saved.');
  expect(stored.size).toBe(0);
});

it('triggers debounced live search 220ms after typing without requiring Enter', async () => {
  vi.useFakeTimers();
  try {
    const fetch = vi.fn(async (path: string) => {
      if (path.startsWith('/graph')) return graph;
      return [item(path.includes('q=rust') ? 'Rust hit' : 'Initial')];
    });
    const { sdk } = createTestUiSdk('agistack.memory-graph', { fetch });
    render(<MemoryGraphPanel sdk={sdk} />);
    await act(() => vi.advanceTimersByTimeAsync(0));
    expect(screen.getByText('Initial')).toBeVisible();

    fireEvent.change(screen.getByRole('searchbox'), { target: { value: 'rust' } });
    // Before 220ms debounce elapses, search has not fired yet.
    expect(fetch.mock.calls.some(([p]) => p.includes('q=rust'))).toBe(false);

    await act(() => vi.advanceTimersByTimeAsync(250));
    expect(fetch.mock.calls.some(([p]) => p.includes('q=rust'))).toBe(true);
    expect(screen.getByText('Rust hit')).toBeVisible();
  } finally {
    vi.useRealTimers();
  }
});


it('rejects memory and graph responses that belong to a different tenant', async () => {
  const { sdk } = createTestUiSdk('agistack.memory-graph', {
    fetch: async path => path.startsWith('/graph')
      ? { ...graph, project_id: 'another' } : [{ ...item('Wrong tenant'), project_id: 'another' }],
  });
  const principal = sdk.auth.getPrincipal()!;
  vi.spyOn(sdk.auth, 'getPrincipal').mockReturnValue({ ...principal, tenant_id: 'tenant' });
  render(<MemoryGraphPanel sdk={sdk} />);
  await screen.findByText('Memories could not be refreshed.');
  fireEvent.click(screen.getByRole('button', {name:'Knowledge Graph'}));
  await screen.findByText('The graph could not be refreshed.');
  expect(document.body).not.toHaveTextContent(/Wrong tenant|Project A/);
});
