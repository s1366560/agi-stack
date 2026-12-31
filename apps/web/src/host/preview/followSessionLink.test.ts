import { act, renderHook } from '@testing-library/react';
import { expect, it, vi } from 'vitest';
import type { UiAssemblyViewDto } from '@/generated/UiAssemblyViewDto';
import { agentSurface } from '../frame/agentSurface';
import { useShellRoutes } from '../layout/useRouteSession';

function setup() {
  const chat=agentSurface(()=>null)!;
  const showNotice=vi.fn();
  const post=vi.fn();
  const frame=new AbortController();
  chat.connect(post,frame.signal);
  const activeViewId='agistack.agent-runtime:chat';
  const canvasViews=[{plugin_id:'agistack.agent-runtime',full_view_id:activeViewId,view:{id:'chat'}} as UiAssemblyViewDto];
  const hook=renderHook(({session,grants})=>useShellRoutes({
    chat,activeViewId,grants,activeScopeKey:session,workflowSlot:false,chatUnavailable:false,showNotice,
    showSettingsRoute:vi.fn(),canvasViews,setPluginTab:vi.fn(),setActiveViewId:vi.fn(),closePalette:vi.fn(),
  }),{initialProps:{session:'b',grants:'owner'}});
  const request=()=>hook.result.current.applyHostRoute({kind:'view',group:'work',tab:'chat',sessionId:'a',resultId:'d1'});
  return {chat,showNotice,post,hook,request,stop:()=>{hook.unmount();frame.abort();}};
}

it('selects the authorized session once and waits for its scope before opening a versioned result',()=>{
  const {chat,post,hook,request,stop}=setup();
  act(request);
  expect(post).not.toHaveBeenCalled();
  const catalog={sessions:['a','b'],sessionSummaries:{},activeSessionId:'b',catalogReady:true};
  act(()=>{chat.sessions(catalog);chat.sessions(catalog);});
  expect(post).toHaveBeenCalledExactlyOnceWith({method:'select',args:['a'],id:expect.any(Number)});
  expect(hook.result.current.routeResult).toBe('d1');
  expect(hook.result.current.resultId).toBeUndefined();
  hook.rerender({session:'a',grants:'owner'});
  expect(hook.result.current.resultId).toBe('d1');
  act(()=>hook.result.current.preview('a','d1'));
  expect(hook.result.current.resultId).toBeUndefined();
  act(()=>hook.result.current.preview('a','d2'));
  expect(hook.result.current.resultId).toBe('d2');
  hook.rerender({session:'a',grants:'other'});
  expect(hook.result.current.resultId).toBeUndefined();
  stop();
});

it('retires a missing link and ignores later session events',()=>{
  const {chat,post,hook,request,showNotice,stop}=setup();
  act(request);
  act(()=>chat.sessions({sessions:['b'],sessionSummaries:{},activeSessionId:'b',catalogReady:true}));
  act(()=>chat.sessions({sessions:['b','a'],sessionSummaries:{},activeSessionId:'b',catalogReady:true}));
  expect(showNotice).toHaveBeenCalledOnce();
  expect(post).not.toHaveBeenCalled();
  hook.rerender({session:'a',grants:'owner'});
  expect(hook.result.current.resultId).toBeUndefined();
  stop();
});
