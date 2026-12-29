import { act, cleanup, fireEvent, render, screen, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import { createTestUiSdk } from '@agistack/plugin-testkit/ui';
import type { HostRuntimeBridgeApi, RecoveryStore } from '@agistack/plugin-ui-sdk';
import { AgentPortsProvider, type AgentPorts } from '../ports';
import { AgentRuntimeProvider, useAgentRuntime } from '../AgentRuntimeContext';
import { useComposerDraft } from './useComposerDraft';
import { DraftPicker } from './DraftPicker';
import { useSessionStore } from '../sessionStore';
import { RecoveryProvider } from '../recovery';

afterEach(()=>{cleanup();useSessionStore.getState().reset();vi.restoreAllMocks();});

function setup(store?:RecoveryStore) {
  const fetch = vi.fn(async () => []);
  const {sdk} = createTestUiSdk('agistack.agent-runtime', {fetch});
  const ports:AgentPorts = {
    workspace: {
      ensureRoot:async()=>'/repo', files:async()=>[], reload:async()=>{},
      draft:(root='/repo')=>({workspace_id:root,revision:1,folders:[{path:root,source_root:root,branch:null,head:null}]}),
    },
    createSocket:()=>({connect(){},close(){},send:()=>true}),
    restoreStage:(_,work)=>work, defaultWorkspaceRoot:'/repo', listSkills:async()=>[],
    refreshByTool:new Map(),onResume:()=>()=>{}, mode:'execute',pendingApproval:false,todoCount:0,
    ModeToggle:()=>null,TodoDock:()=>null,ModelSelector:()=>null,PlanReviewCard:()=>null,
  };
  const host:HostRuntimeBridgeApi = {
    notify:vi.fn(),navigate:vi.fn(),setRuntimeError:vi.fn(),setConnectionStatus:vi.fn(),setActiveScopeKey:vi.fn(),
  };
  let editor!:ReturnType<typeof useComposerDraft>;
  let runtime!:ReturnType<typeof useAgentRuntime>;
  function Chat() {
    runtime = useAgentRuntime();
    editor = useComposerDraft(null,sdk.routes,'en',runtime.localSession?.id);
    return <><DraftPicker/><button onClick={()=>void runtime.handleNewSession()}>New</button></>;
  }
  const content = (active:boolean) => <AgentPortsProvider value={ports}>
    <AgentRuntimeProvider sdk={sdk} hostRuntime={host}>{active && <Chat/>}</AgentRuntimeProvider>
  </AgentPortsProvider>;
  const resolve = () => store!;
  const view = (active:boolean) => store
    ? <RecoveryProvider value={resolve}>{content(active)}</RecoveryProvider> : content(active);
  const {rerender,unmount} = render(view(true));
  return {unmount, editor:()=>editor,runtime:()=>runtime, show:(active:boolean)=>rerender(view(active))};
}

it('offers retry instead of waiting indefinitely if the first draft cannot be saved',async()=>{
  const saveDraft = vi.fn().mockRejectedValueOnce(Error('unavailable')).mockResolvedValue(undefined);
  const {runtime} = setup({
    load:async()=>({draft:'',operations:[]}),saveDraft,forget:async()=>false,remember:async()=>false,onForget:()=>()=>{},
  });
  await waitFor(()=>expect(runtime().restoreIssue).toBe('draft'));
  expect(runtime().localSession).toBeUndefined();
  act(()=>runtime().retryRestore?.());
  await waitFor(()=>expect(runtime().localSession).toBeTruthy());
  expect(runtime().restoreIssue).toBeUndefined();
});

it('keeps local files across page changes and clears them on provider teardown', async () => {
  const url = vi.fn();
  const previous = URL;
  vi.stubGlobal('URL',class extends previous {
    static createObjectURL=()=> 'blob:temporary';
    static revokeObjectURL=url;
  });
  try {
    const {editor,runtime,show,unmount} = setup();
    await waitFor(()=>expect(runtime().localSession).toBeTruthy());
    await act(()=>editor().attachFiles([new File(['file'],'preview.png',{type:'image/png'})] as unknown as FileList));
    const previousFile = editor().staged[0];
    show(false);
    expect(url).not.toHaveBeenCalled();
    show(true);
    expect(editor().staged).toEqual([previousFile]);
    unmount();
    expect(url).toHaveBeenCalledWith('blob:temporary');
  } finally {
    vi.unstubAllGlobals();
  }
});

it('does not reuse the current default draft if its only content is a local file', async () => {
  const {editor,runtime} = setup();
  await waitFor(()=>expect(runtime().localSession).toBeTruthy());
  const before = runtime().localSession!.id;
  expect(screen.queryByRole('combobox')).toBeNull();
  await act(()=>editor().attachFiles([new File(['data'],'a.txt')] as unknown as FileList));
  fireEvent.click(screen.getByText('New'));
  await waitFor(()=>expect(runtime().localSession!.id).not.toBe(before));
  expect(editor().staged).toEqual([]);
  const picker = await screen.findByRole('combobox',{name:'Unsent drafts'});
  fireEvent.change(picker,{target:{value:before}});
  await waitFor(()=>expect(editor().staged[0]?.filename).toBe('a.txt'));
  await waitFor(()=>expect(screen.queryByRole('combobox')).toBeNull());
});

it('recovers an indexed workspace draft for editing without sending to a different environment', async()=>{
  const id='sess-'+crypto.randomUUID();
  const snapshot={id,preset:null,mode:'execute',selection:{workspace_id:'repo',revision:2,
    folders:[{source_root:'/private/repo',path:'/private/repo',branch:null,head:null}]}};
  const load=(key:string)=>async()=>({draft:key==='draft/workspace'?JSON.stringify(snapshot):key===id?'unfinished':'',operations:[]});
  const records = new Map<string,RecoveryStore>();
  const stores=(key:string)=>{
    if (!records.has(key)) records.set(key,{load:load(key),saveDraft:async()=>{},forget:async()=>false,
      remember:async()=>false,onForget:()=>()=>{}});
    return records.get(key)!;
  };
  const fetch=vi.fn(async (path:string) => path==='/sessions' ? [{session_id:'saved'}]
    : path==='/sessions/saved' ? {session_id:'saved',tool_cards:[],pending_hitl_calls:[]} : []);
  const {sdk}=createTestUiSdk('agistack.agent-runtime',{fetch});
  const host={notify:vi.fn(),navigate:vi.fn(),setRuntimeError:vi.fn(),setConnectionStatus:vi.fn(),setActiveScopeKey:vi.fn()};
  let runtime!:ReturnType<typeof useAgentRuntime>;
  function Chat() {
    runtime=useAgentRuntime();
    const active=useSessionStore(s=>s.activeSessionId);
    const editor=useComposerDraft(active,sdk.routes,'en',runtime.localSession?.id);
    return <><DraftPicker/><p>{editor.text}</p></>;
  }
  const ports:AgentPorts={createSocket:()=>({connect(){},close(){},send:()=>true}),
    restoreStage:(_,work)=>work,defaultWorkspaceRoot:null,listSkills:async()=>[],refreshByTool:new Map(),onResume:()=>()=>{},
    mode:'execute',pendingApproval:false,todoCount:0,ModeToggle:()=>null,TodoDock:()=>null,ModelSelector:()=>null,PlanReviewCard:()=>null};
  render(<RecoveryProvider value={stores}><AgentPortsProvider value={ports}>
    <AgentRuntimeProvider sdk={sdk} hostRuntime={host}><Chat/></AgentRuntimeProvider>
  </AgentPortsProvider></RecoveryProvider>);
  const picker=await screen.findByRole('combobox',{name:'Unsent drafts'});
  expect(screen.queryByText('unfinished')).toBeNull();
  fireEvent.change(picker,{target:{value:id}});
  await screen.findByText('unfinished');
  expect(runtime.localSession?.selection?.workspace_id).toBe('repo');
  fetch.mockClear();
  expect(await runtime.handleSendMessage('unfinished')).toBe(false);
  expect(fetch).not.toHaveBeenCalled();
});
