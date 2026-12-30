import { act, cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import type { HostRuntimeBridgeApi } from '@agistack/plugin-ui-sdk';
import { AgentPortsProvider, type AgentPorts } from './ports';
import { useSessionStore } from './sessionStore';
import { useAgentRuntimeController } from './useAgentRuntimeController';
import { useComposerDraft } from './composer/useComposerDraft';

afterEach(() => {
  cleanup();
  useSessionStore.getState().reset();
});

async function setup(list?: () => Promise<unknown>) {
  const fetch = vi.fn(async (path: string, init?: RequestInit): Promise<unknown> => {
    if (path === '/sessions') return list ? list() : [{ session_id: 'saved' }];
    if (path === '/sessions/saved/title') return {updated:true};
    if (path === '/sessions/saved') return { session_id: 'saved', tool_cards: [], pending_hitl_calls: [] };
    if (path.endsWith('/attachments') && init?.method === 'POST') {
      const { session_id, filename } = JSON.parse(String(init.body));
      return { session_id, filename, id: 'uploaded' };
    }
    return [];
  });
  const { sdk } = createTestUiSdk('agistack.agent-runtime', { fetch });
  let command!: (name: string) => void;
  let resume!: (id: string) => void;
  const host: HostRuntimeBridgeApi = {
    setConnectionStatus: vi.fn(), setRuntimeError: vi.fn(), setActiveScopeKey: vi.fn(),
    notify: vi.fn(), navigate: vi.fn(),
    onMenuCommand: cb => { command = cb; return () => {}; },
  };
  const connect = vi.fn();
  const close = vi.fn();
  const ports: AgentPorts = {
    workspace: {
      ensureRoot: async () => '/default', files: async () => [], reload: async () => {},
      draft: (path = '/default') => ({
        workspace_id: path, revision: 1, folders: [{ path, source_root: path, branch: null, head: null }],
      }),
    },
    createSocket: () => ({ connect, close, send: () => true }),
    restoreStage: (_, work) => work, defaultWorkspaceRoot: '/default',
    listSkills: async () => [], refreshByTool: new Map(), onResume: fn => { resume = fn; return () => {}; },
    mode: 'execute', pendingApproval: false, todoCount: 0,
    ModeToggle: () => null, TodoDock: () => null, ModelSelector: () => null, PlanReviewCard: () => null,
  };
  const { result, rerender, unmount } = renderHook(() => {
    const actions = useAgentRuntimeController(sdk, host);
    const active = useSessionStore(s => s.activeSessionId);
    const editor = useComposerDraft(active, sdk.routes, 'en', actions.localSession?.id);
    return { actions, active, editor };
  }, { wrapper: ({ children }) => <AgentPortsProvider value={ports}>{children}</AgentPortsProvider> });
  await waitFor(() => expect(result.current.active).toBe('saved'));
  await act(() => result.current.actions.handleNewSession('/project'));
  act(() => {
    result.current.actions.editDraft?.({ mode: 'plan', preset: 'reviewer' });
    result.current.editor.setDraft('unfinished');
  });
  await act(() => result.current.editor.attachFiles([new File(['hello'], 'proof.txt')] as unknown as FileList));
  const draft = result.current.actions.localSession!;
  const attachment = result.current.editor.staged[0];
  await act(() => result.current.actions.selectAndHydrate('saved'));
  expect(result.current.editor.text).toBe('');
  expect(result.current.editor.staged).toEqual([]);
  act(() => result.current.editor.setDraft('saved session input'));
  return { result, draft, attachment, fetch, host, menu: () => command('new-session'),
    ports, connect, close, rerender, unmount, resume: () => resume('saved') };
}

it('reports the failed session action without copying a server diagnostic into the shell', async () => {
  const { result, host, fetch } = await setup();
  fetch.mockRejectedValueOnce(new Error('private server response'));
  await act(() => result.current.actions.handleRenameSession('saved', 'new title'));
  expect(host.notify).toHaveBeenCalledWith('Could not rename the session.');
  expect(result.current.editor.text).toBe('saved session input');
});

it.each(['declined', 'mismatched', 'timeout'])('rechecks the list once after a %s deletion and keeps the composer', async scenario => {
  const { result, host, fetch } = await setup();
  fetch.mockClear();
  if (scenario === 'timeout') fetch.mockRejectedValueOnce(new Error('private error'));
  else fetch.mockResolvedValueOnce(scenario === 'declined' ? {id:'saved',deleted:false} : {id:'other',deleted:true});
  await act(() => result.current.actions.handleDeleteSession('saved'));
  expect(fetch.mock.calls.map(([path, init]) => [path, init?.method])).toEqual([
    ['/sessions/saved', 'DELETE'], ['/sessions', undefined],
  ]);
  expect(host.notify).toHaveBeenCalledWith(scenario === 'declined'
    ? 'Could not delete the session.' : 'Deletion is unconfirmed. Check the session list.');
  expect(result.current.active).toBe('saved');
  expect(result.current.editor.text).toBe('saved session input');
});

it('ignores a late delete receipt for a recreated session and prevents duplicate requests', async () => {
  const { result, fetch } = await setup();
  let finish!: () => void;
  fetch.mockClear().mockImplementationOnce(() => new Promise(resolve => {
    finish = () => resolve({id:'saved',deleted:true});
  }));
  const pending = result.current.actions.handleDeleteSession('saved');
  await result.current.actions.handleDeleteSession('saved');
  act(() => {
    const store = useSessionStore.getState();
    store.setSessionSummaries([{...store.sessionSummaries.saved, created_at_ms:123}]);
  });
  await act(async () => { finish(); await pending; });
  expect(fetch.mock.calls.filter(([,init])=>init?.method==='DELETE')).toHaveLength(1);
  expect(useSessionStore.getState().sessions).toEqual(['saved']);
  expect(result.current.active).toBe('saved');
  expect(result.current.editor.text).toBe('saved session input');
});

it('returns to the unsent draft after deleting the last saved session', async () => {
  const { result, draft, attachment, fetch } = await setup();
  fetch.mockResolvedValueOnce({id:'saved',deleted:true});
  await act(() => result.current.actions.handleDeleteSession('saved'));
  expect(result.current.active).toBeNull();
  expect(result.current.actions.localSession).toEqual(draft);
  expect(result.current.editor.text).toBe('unfinished');
  expect(result.current.editor.staged).toEqual([attachment]);
});

it('keeps the active transport and composer when a hydration provider changes', async () => {
  const { ports, result, fetch, rerender, unmount, connect, close } = await setup();
  fetch.mockClear();
  await act(async () => {
    Object.assign(ports, { refreshByTool: new Map([['review', vi.fn()]]) });
    rerender();
  });
  expect(close).not.toHaveBeenCalled();
  expect(connect).toHaveBeenCalledTimes(1);
  expect(fetch).not.toHaveBeenCalled();
  expect(result.current.editor.text).toBe('saved session input');
  unmount();
  expect(close).toHaveBeenCalledTimes(1);
});

it('resumes unsent input, environment and staged files on global New after visiting a saved session', async () => {
  const { result, draft, attachment, menu, fetch } = await setup();
  act(menu);
  expect(result.current.actions.localSession).toEqual(draft);
  expect(result.current.editor.text).toBe('unfinished');
  expect(result.current.editor.staged).toEqual([attachment]);
  expect(fetch.mock.calls.every(([, init]) => init?.method !== 'POST')).toBe(true);
  await act(async () => {
    expect(await result.current.editor.uploadStaged(draft.id, [attachment.id])).toEqual(['uploaded']);
  });
  expect(fetch).toHaveBeenCalledWith('/sessions/' + draft.id + '/attachments', expect.objectContaining({ method: 'POST' }));
});

it.each(['workspace', 'copy'])('starts empty for an explicit %s action', async action => {
  const { result, draft } = await setup();
  if (action === 'workspace') await act(() => result.current.actions.handleNewSession('/project'));
  else await act(async () => result.current.actions.copyEnvironment?.(draft.selection!));
  expect(result.current.actions.localSession?.id).not.toBe(draft.id);
  expect(result.current.actions.localSession).toMatchObject({ selection: draft.selection, mode: 'execute', preset: null });
  expect(result.current.editor.text).toBe('');
  expect(result.current.editor.staged).toEqual([]);
  const fresh = result.current.actions.localSession!;
  act(() => result.current.editor.setDraft('another message'));
  await act(async () => result.current.actions.resumeDraft?.(draft.id));
  expect(result.current.editor.text).toBe('unfinished');
  expect(result.current.editor.staged).toEqual([expect.objectContaining({filename:'proof.txt'})]);
  expect(result.current.actions.localSession).toEqual(draft);
  await act(async () => result.current.actions.resumeDraft?.(fresh.id));
  expect(result.current.editor.text).toBe('another message');
  expect(result.current.editor.staged).toEqual([]);
});

it('does not publish a declined rename to the sidebar or overwrite the composer', async () => {
  const { result, host, fetch } = await setup();
  fetch.mockResolvedValueOnce({updated:false});
  await act(() => result.current.actions.handleRenameSession('saved', 'not saved'));
  expect(useSessionStore.getState().sessionSummaries.saved?.title).not.toBe('not saved');
  expect(host.notify).toHaveBeenCalledWith('Could not rename the session.');
  expect(result.current.editor.text).toBe('saved session input');
});

it('ignores a stale session read that resolves after a confirmed rename', async () => {
  const initial = [{session_id:'saved',title:'Before'}];
  let finish!: (rows:typeof initial) => void;
  const delayed = new Promise<typeof initial>(resolve => {finish=resolve;});
  const list = vi.fn().mockResolvedValueOnce(initial).mockReturnValue(delayed);
  const {result,resume} = await setup(list);
  act(resume);
  expect(list).toHaveBeenCalledTimes(2);
  await act(() => result.current.actions.handleRenameSession('saved','After'));
  await act(async () => {finish(initial); await delayed;});
  expect(useSessionStore.getState().sessionSummaries.saved?.title).toBe('After');
  expect(result.current.editor.text).toBe('saved session input');
});
