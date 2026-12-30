import { act, cleanup, fireEvent, screen, waitFor, within } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { AgentPortsProvider, AgentRuntimeProvider, ChatWorkbench } from '@agistack/agent-runtime-ui';
import type { AgentPorts } from '@agistack/agent-runtime-ui/ports';
import { useAgentRuntime } from '@agistack/agent-runtime-ui/provider';
import { useSessionStore } from '@agistack/agent-runtime-ui/testing';
import { host, render, testSdk } from '@/integration/render';
import type { SessionSnapshotDto } from '@/generated/SessionSnapshotDto';

afterEach(() => {
  cleanup();
  useSessionStore.getState().reset();
});

function gate() {
  let release!: () => void;
  const pending = new Promise<void>(resolve => { release = resolve; });
  return { pending, release };
}

function start({ workspace = false, empty = false, failFirst = false, initialModel = 'ready', legacyHost = false,
  canConfigureModel = true, copyText = vi.fn(async (_value:string) => {}) } = {}) {
  let target = 'local';
  let model = initialModel, capacity: number|null=32000, contextTokens=8000;
  const openSettings=vi.fn();
  const catalog = gate(), history = gate();
  let attempts = 0;
  const client = testSdk('agent-runtime');
  const fetch = vi.fn(async (path: string, init?: RequestInit) => {
    if (path==='/presets?view=model' || path==='/presets?view=model&session_id=saved' || path==='/presets?view=model&session_id=created') {
      if (model==='offline') throw new Error('offline');
      const echo=model==='echo';
      const binding = {provider:echo?'local':'provider',model,llm_intelligence:!echo,context_limit:echo?null:capacity};
      return !legacyHost && path.includes('&session_id=') ? {target,binding:model==='missing'?null:binding} : binding;
    }
    if (path==='/sessions/saved?view=context') return contextTokens;
    if (path === '/sessions') {
      if (init?.method === 'POST') return { session_id: 'created' };
      await catalog.pending;
      if (failFirst && attempts++ === 0) throw new Error('offline');
      return empty ? [] : [{ session_id: 'saved' }];
    }
    if (path === '/permissions') return { preset: 'read_only' };
    if (path === '/sessions/saved' || path === '/sessions/created') {
      await history.pending;
      return {
        session_id: path.slice(10), tool_cards: [], pending_hitl_calls: [], current_turn: 0, event_count: 0,
        total_usage: { prompt_tokens: 0, completion_tokens: 0, cached_tokens: 0, cache_write_tokens: 0 },
        active_surface_count: 0, plugin_projections: {}, team_tasks: [], last_turn_end_reason: null,
        pending_inbox_next_turn: 0, pending_inbox_next_step: 0,
      } satisfies SessionSnapshotDto;
    }
    return [];
  });
  const sdk = { ...client, routes: {
    ...client.routes, fetch: fetch as typeof client.routes.fetch,
    fetchWithHeaders: async <T,>(path: string, init?: RequestInit) => ({
      data: await fetch(path, init) as T, headers: new Headers(),
    }),
  } };
  const ports: AgentPorts = {
    canConfigureModel,
    media: {copyText,download: vi.fn()},
    workspace: workspace ? {
      ensureRoot: async () => '/project', files: async () => [], reload: async () => {},
      draft: () => ({
        workspace_id: 'local', revision: 1,
        folders: [{ path: '/project', source_root: '/project', branch: null, head: null }],
      }),
    } : undefined,
    createSocket: () => ({ connect() {}, close() {}, send: () => true }),
    restoreStage: (_, work) => work, defaultWorkspaceRoot: null,
    listSkills: async () => [], refreshByTool: new Map(), onResume: () => () => {},
    mode: 'execute', pendingApproval: false, todoCount: 0,
    ModeToggle: () => null, TodoDock: () => null, ModelSelector: () => <button>Local model picker</button>, PlanReviewCard: () => null,
  };
  const send = vi.fn();
  function Chat() {
    const runtime = useAgentRuntime();
    return <>
      <button onClick={() => void runtime.handleNewSession()}>New local draft</button>
      <ChatWorkbench sdk={sdk} onOpenModelsSettings={openSettings} onSend={send} onSteer={vi.fn()} onCancel={vi.fn()} onFork={vi.fn()} />
    </>;
  }
  render(<AgentPortsProvider value={ports}>
    <AgentRuntimeProvider sdk={sdk} hostRuntime={host}><Chat /></AgentRuntimeProvider>
  </AgentPortsProvider>);
  return { catalog, history, send, openSettings, fetch,
    target(next:string) {target=next;},
    binding(next:string,limit:number|null=32000) {model=next;capacity=limit;},
    context(n:number) {contextTokens=n;},
    focus() { fireEvent(window,new Event('focus')); },
  };
}

it.each([false, true])('waits for a session owner before accepting the first input (workspace %s)', async workspace => {
  const { catalog, history, send } = start({ workspace });
  expect(screen.queryByRole('textbox')).toBeNull();
  expect(document.querySelector('.starter-chip')).toBeNull();
  await act(async () => catalog.release());
  const editor = await screen.findByRole('textbox');
  expect(useSessionStore.getState().activeSessionId).toBe('saved');
  fireEvent.change(editor, { target: { value: 'first message' } });
  await act(async () => history.release());
  expect(screen.getByRole('textbox')).toBe(editor);
  expect(editor).toHaveValue('first message');
  fireEvent.click(document.querySelector('.composer-send-btn')!);
  await waitFor(() => expect(send).toHaveBeenCalledWith('first message'));
});

it('keeps a new workspace draft when an older session listing arrives', async () => {
  const { catalog, send } = start({ workspace: true });
  fireEvent.click(screen.getByText('New local draft'));
  const editor = await screen.findByRole('textbox');
  fireEvent.change(editor, { target: { value: 'private draft' } });
  await act(async () => catalog.release());
  expect(useSessionStore.getState().activeSessionId).toBeNull();
  expect(screen.getByRole('textbox')).toHaveValue('private draft');
  expect(send).not.toHaveBeenCalled();
});

it('can send without a workspace after the last saved session is removed', async () => {
  const { catalog, history, send } = start({ empty: true });
  await act(async () => { catalog.release(); history.release(); });
  await waitFor(() => expect(useSessionStore.getState().activeSessionId).toBe('created'));
  act(() => useSessionStore.getState().removeSessionLocal('created'));
  const editor = await screen.findByRole('textbox');
  fireEvent.change(editor, { target: { value: 'start again' } });
  fireEvent.click(document.querySelector('.composer-send-btn')!);
  await waitFor(() => expect(send).toHaveBeenCalledWith('start again'));
});

it('keeps recovery and local draft creation available after a failed listing', async () => {
  const { catalog } = start({ workspace: true, failFirst: true });
  await act(async () => catalog.release());
  expect(await screen.findByRole('alert')).toBeVisible();
  expect(screen.queryByRole('textbox')).toBeNull();
  fireEvent.click(screen.getByText('New local draft'));
  expect(await screen.findByRole('textbox')).toBeEnabled();
});

it('never moves unbound input into a conversation discovered on retry', async () => {
  const { catalog, history, send } = start({ failFirst: true });
  await act(async () => catalog.release());
  const alert = await screen.findByRole('alert');
  expect(screen.queryByRole('textbox')).toBeNull();
  fireEvent.click(within(alert).getByRole('button'));
  await waitFor(() => expect(useSessionStore.getState().activeSessionId).toBe('saved'));
  await act(async () => history.release());
  expect(screen.getByRole('textbox')).toHaveValue('');
  expect(send).not.toHaveBeenCalled();
});

it('keeps user text and files while explicitly previewing echo and configuring a model',async()=>{
  const runner=start({workspace:true,initialModel:'echo'});
  fireEvent.click(screen.getByText('New local draft'));
  const editor=await screen.findByRole('textbox');
  await act(async()=>runner.catalog.release());
  expect(await screen.findByText(/cannot run tasks/i)).toBeVisible();
  fireEvent.change(editor,{target:{value:'show my files'}});
  fireEvent.change(document.querySelector('input[type=file]')!,{target:{files:[new File(['secret'],'draft.txt')]}});
  expect(await screen.findByText('draft.txt')).toBeVisible();
  expect(document.querySelector('.composer-send-btn')).toBeDisabled();
  fireEvent.keyDown(editor,{key:'Enter'});
  expect(screen.getByText('Connection test').closest('details')).not.toHaveAttribute('open');
  fireEvent.click(screen.getByText('Connection test'));
  fireEvent.click(screen.getByRole('button',{name:/try echo/i}));
  const result=await screen.findByTestId('echo-preview');
  expect(result.textContent).toBe('show my files');
  fireEvent.change(editor,{target:{value:'new question'}});
  expect(screen.queryByTestId('echo-preview')).toBeNull();
  fireEvent.change(editor,{target:{value:'show my files'}});
  expect(screen.queryByTestId('echo-preview')).toBeNull();
  expect(screen.queryByText('Completed')).not.toBeInTheDocument();
  expect(runner.fetch.mock.calls.every(([path,init])=>!path.includes('show my files') && !init?.body)).toBe(true);
  fireEvent.click(screen.getByRole('button',{name:'Configure model'}));
  expect(runner.openSettings).toHaveBeenCalledOnce();
  runner.binding('ready');
  runner.focus();
  await waitFor(()=>expect(document.querySelector('.composer-send-btn')).toBeEnabled());
  expect(editor).toHaveValue('show my files');
  expect(screen.getByText('draft.txt')).toBeVisible();
  expect(screen.queryByTestId('echo-preview')).toBeNull();
  expect(runner.send).not.toHaveBeenCalled();
});

it('copies only an administrator request when model configuration is unavailable', async () => {
  const copyText = vi.fn(async (_value:string) => {});
  const runner = start({workspace:true,initialModel:'echo',canConfigureModel:false,copyText});
  fireEvent.click(screen.getByText('New local draft'));
  const editor = await screen.findByRole('textbox');
  await act(async()=>runner.catalog.release());
  expect(await screen.findByText(/administrator/i)).toBeVisible();
  expect(screen.queryByRole('button',{name:'Configure model'})).toBeNull();
  expect(screen.getByRole('button',{name:/try echo/i})).toBeEnabled();
  fireEvent.change(editor,{target:{value:'private text'}});
  fireEvent.change(document.querySelector('input[type=file]')!,{target:{files:[new File(['secret'],'private.txt')]}});
  await screen.findByText('private.txt');
  fireEvent.click(screen.getByRole('button',{name:/copy setup request/i}));
  expect(await screen.findByText(/request copied/i)).toBeVisible();
  expect(copyText).toHaveBeenCalledOnce();
  expect(copyText.mock.calls[0][0]).toMatch(/model/i);
  expect(copyText.mock.calls[0][0]).not.toMatch(/private|secret|project|workspace_id/i);
  expect(runner.openSettings).not.toHaveBeenCalled();
  expect(editor).toHaveValue('private text');
  runner.binding('ready');
  runner.focus();
  await waitFor(() => expect(document.querySelector('.composer-send-btn')).toBeEnabled());
  expect(screen.queryByRole('button',{name:/copy setup request/i})).toBeNull();
  expect(runner.send).not.toHaveBeenCalled();
});

it('keeps the administrator request selectable if clipboard access fails', async () => {
  const copyText = vi.fn(async (_value:string) => { throw Error('denied'); });
  const runner = start({workspace:true,initialModel:'echo',canConfigureModel:false,copyText});
  fireEvent.click(screen.getByText('New local draft'));
  const editor = await screen.findByRole('textbox');
  await act(async()=>runner.catalog.release());
  fireEvent.change(editor,{target:{value:'keep typing'}});
  fireEvent.click(await screen.findByRole('button',{name:/copy setup request/i}));
  expect(await screen.findByText(/copy manually/i)).toBeVisible();
  expect(screen.getByText(copyText.mock.calls[0][0])).toBeVisible();
  expect(editor).toHaveValue('keep typing');
  expect(runner.send).not.toHaveBeenCalled();
});

it.each(['echo','offline','another'])('holds a draft if the binding changes to %s at submit',async next=>{
  const runner=start();
  await act(async()=>{runner.catalog.release();runner.history.release();});
  const editor=await screen.findByRole('textbox');
  fireEvent.change(editor,{target:{value:'keep me'}});
  runner.binding(next);
  await act(async()=>fireEvent.click(document.querySelector('.composer-send-btn')!));
  expect(runner.send).not.toHaveBeenCalled();
  expect(editor).toHaveValue('keep me');
});

it('compares the current surface with the selected window, independent of cumulative usage',async()=>{
  const runner=start();
  await act(async()=>{runner.catalog.release();runner.history.release();});
  const store = useSessionStore.getState();
  const refresh=(count:number)=>act(()=>store.hydrateSession('saved',[],{
    ...useSessionStore.getState().snapshotsBySession.saved!, event_count:count,active_surface_count:2,
    current_turn:1,last_turn_end_reason:'completed',
    total_usage:{prompt_tokens:30000,completion_tokens:10000,cached_tokens:0,cache_write_tokens:0}
  }));
  refresh(5);
  fireEvent.click(await screen.findByRole('button',{name:/Context usage/}));
  expect(await screen.findByRole('progressbar')).toHaveAttribute('aria-valuenow','25');
  expect(screen.getByTestId('context-meter-count')).toHaveTextContent('8.0k / 32.0k');
  runner.binding('larger',128000);
  runner.focus();
  await waitFor(()=>expect(screen.getByRole('progressbar')).toHaveAttribute('aria-valuenow','6'));
  runner.context(4000);
  refresh(8);
  await waitFor(()=>expect(screen.getByRole('progressbar')).toHaveAttribute('aria-valuenow','3'));
  expect(screen.getByText('40000')).toBeVisible();
  runner.binding('unlisted',null);
  runner.focus();
  await waitFor(()=>expect(screen.queryByRole('progressbar')).toBeNull());
  expect(screen.getByTestId('context-meter-count')).toHaveTextContent('4.0k');
  expect(screen.getByText('40000')).toBeVisible();
});

it.each(['cloud', 'device:qa'])('shows only the confirmed %s model and restores local controls', async target => {
  const runner = start();
  runner.target(target);
  runner.binding('target-model');
  await act(async () => { runner.catalog.release(); runner.history.release(); });
  const label = await screen.findByTestId('execution-model');
  expect(label).toHaveTextContent('target-model');
  expect(label).toHaveAttribute('data-target',target);
  expect(screen.queryByText('Local model picker')).toBeNull();
  expect(screen.queryByRole('button',{name:/Context usage/})).toBeNull();
  const editor = await screen.findByRole('textbox');
  fireEvent.change(editor,{target:{value:'work in progress'}});
  runner.binding('missing');
  runner.focus();
  expect(await screen.findByText(/cannot confirm the execution model/i)).toBeVisible();
  expect(screen.queryByText('target-model')).toBeNull();
  expect(screen.queryByText('Local model picker')).toBeNull();
  expect(screen.queryByRole('button',{name:/configure model/i})).toBeNull();
  expect(document.querySelector('.composer-send-btn')).toBeDisabled();
  runner.binding('next-model');
  runner.focus();
  expect(await screen.findByText('next-model')).toBeVisible();
  expect(document.querySelector('.composer-send-btn')).toBeEnabled();
  runner.target('local');
  runner.focus();
  expect(await screen.findByText('Local model picker')).toBeVisible();
  expect(screen.queryByTestId('execution-model')).toBeNull();
  expect(editor).toHaveValue('work in progress');
  expect(runner.send).not.toHaveBeenCalled();
});

it('holds a draft when only the execution target changes before submission', async () => {
  const runner=start();
  await act(async()=>{runner.catalog.release();runner.history.release();});
  const editor=await screen.findByRole('textbox');
  fireEvent.change(editor,{target:{value:'stay put'}});
  runner.target('device:one');
  await act(async()=>fireEvent.click(document.querySelector('.composer-send-btn')!));
  expect(runner.send).not.toHaveBeenCalled();
  expect(editor).toHaveValue('stay put');
  expect(await screen.findByTestId('execution-model')).toHaveAttribute('data-target','device:one');
  runner.target('device:two');
  await act(async()=>fireEvent.click(document.querySelector('.composer-send-btn')!));
  expect(runner.send).not.toHaveBeenCalled();
  await act(async()=>fireEvent.click(document.querySelector('.composer-send-btn')!));
  expect(runner.send).toHaveBeenCalledExactlyOnceWith('stay put');
});

it('retains local chat on a legacy host with a direct model response and no target port', async()=>{
  const runner=start({legacyHost:true});
  await act(async()=>{runner.catalog.release();runner.history.release();});
  const editor=await screen.findByRole('textbox');
  const picker=await screen.findByText('Local model picker');
  await act(async()=>runner.focus());
  expect(screen.getByText('Local model picker')).toBe(picker);
  runner.binding('replacement');
  runner.focus();
  await waitFor(()=>expect(screen.getByText('Local model picker')).not.toBe(picker));
  fireEvent.change(editor,{target:{value:'still local'}});
  await act(async()=>fireEvent.click(document.querySelector('.composer-send-btn')!));
  expect(runner.send).toHaveBeenCalledExactlyOnceWith('still local');
});
