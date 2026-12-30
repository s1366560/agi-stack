import { cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import * as http from '@/services/httpBase';
import { NotificationStore } from '../notifications/store';
import { pendingClient, usePendingNotifications } from '../notifications/pending';
import { connectFrame } from './bridge';

afterEach(() => { cleanup(); vi.restoreAllMocks(); });

function bridge(surface: 'settings'|'views'|'slot', ui = {}, props = {}) {
  const lifecycle = new AbortController();
  const port = { close: vi.fn() } as unknown as MessagePort;
  const send = vi.fn();
  connectFrame({
    surface, name:'records', props:()=>props, send, width:vi.fn(),fail:vi.fn(),
    sdk:{pluginId:'demo',ui} as PluginUiSdk,
  },port,lifecycle.signal);
  const message = (method:string,...args:unknown[]) =>
    port.onmessage!(new MessageEvent('message',{data:{method,args}}));
  return { close:()=>lifecycle.abort(), message, send };
}

const assembly: UiAssemblyDto = {
  active_plugins: ['demo'], plugin_generations: {demo:'g1'}, sandbox_plugins: ['demo'],
  notification_policies: {demo:{
    granted:false, types:['action_required'], actions:['open_record'], reasons:['check'], pending_source:'/pending',
  }},
  views:['records','other'].map(id=>({
    plugin_id:'demo',plugin_name:'Demo',full_view_id:'demo:'+id,asset_url:null,module_url:null,
    view:{id,title:id,description:'',icon:'',nav_group:'',order:1,chrome:'standard',
      renderer:'client_module',entry:'ui/client.mjs',declarative_spec:null},
  })),commands:[],slots:[],settings_sections:[],
};

it('only dispatches the selected host record to its matching live view and never on re-registration',async()=>{
  const store = new NotificationStore();
  const lifetime = new AbortController();
  const sdk = pendingClient(store,'demo','g1',lifetime.signal);
  const fetch = vi.spyOn(http,'pluginFetch').mockResolvedValue({
    items:['records','other'].map((name,i)=>({
      id:'opaque-'+i,sequence:i,revision:3,reason:'check',view_id:'demo:'+name,
    })),
  });
  const navigate = vi.fn();
  renderHook(()=>usePendingNotifications(assembly,{
    tenant_id:'t',user_id:'u',permissions:['demo:read'],email:'',role:'viewer',auth_method:'local',
  },store,navigate));
  await waitFor(()=>expect(store.read().current).toHaveLength(2));
  const frame = bridge('views',sdk);
  const other = bridge('slot',sdk);
  const row = (id:string)=>store.read().current.find(item=>item.viewId==='demo:'+id)!;
  frame.message('pendingListen',1);
  frame.message('pendingListen',2);
  frame.message('pendingStop',1);
  other.message('pendingListen',3);
  other.message('pendingVisible',3,['opaque-1']);
  frame.message('pendingVisible',2,['opaque-0','opaque-1']);
  expect(row('records').suppressWhenVisible).toBe(true);
  expect(row('other').suppressWhenVisible).toBe(false);
  await row('other').action!.run();
  expect(navigate).toHaveBeenCalledWith('demo:other');
  expect(frame.send).not.toHaveBeenCalled();
  const original = row('records').action!;
  const failed = original.run();
  expect(frame.send).toHaveBeenCalledWith({type:'pending',token:2,request:1,args:['opaque-0',3]});
  frame.message('pendingResult',1,1,true);
  frame.message('pendingResult',2,1,false);
  await expect(failed).rejects.toThrow('Pending record unavailable');
  const retry = original.run();
  frame.message('pendingResult',2,1,false);
  frame.message('pendingResult',2,2,true);
  await retry;
  vi.useFakeTimers();
  try {
    const timeout = expect(original.run()).rejects.toThrow('Pending record unavailable');
    await vi.advanceTimersByTimeAsync(30000);
    await timeout;
    expect(store.read().current).toHaveLength(2);
    const stale = original.run();
    frame.close();
    frame.message('pendingResult',2,4,false);
    await stale;
    expect(vi.getTimerCount()).toBe(0);
  } finally {
    vi.useRealTimers();
  }
  await original.run();
  expect(frame.send).toHaveBeenCalledTimes(4);
  expect(other.send).not.toHaveBeenCalled();
  expect(row('records').suppressWhenVisible).toBe(false);
  expect(fetch).toHaveBeenCalledOnce();
  other.close();
  lifetime.abort();
});

it('only forwards typed setting status changes, host-injected open and current view close',()=>{
  const reportIssue = vi.fn(), open = vi.fn(), onCloseView = vi.fn();
  const props = {host:{onCloseView},reportIssue,open};
  for (const surface of ['views','settings','slot'] as const) {
    const frame = bridge(surface,{},props);
    frame.message('reportIssue','write',true);
    frame.message('reportIssue','write',false);
    frame.message('reportIssue','other',true);
    frame.message('reportIssue','read','payload');
    frame.message('open');
    frame.message('close');
    frame.close();
    frame.message('open');
    frame.message('close');
  }
  expect(reportIssue.mock.calls).toEqual([['write',true],['write',false]]);
  expect(open).toHaveBeenCalledOnce();
  expect(onCloseView).toHaveBeenCalledOnce();
});

it('only focuses the originating tab once after a user opens its notification',()=>{
  const publishNotice = vi.fn(), focus = vi.fn();
  const frame = bridge('slot',{publishNotice},{focus});
  frame.message('publish',{id:'failure',title:'Failed',action:{id:'open_record',label:'Open tab',token:7}});
  expect(publishNotice).toHaveBeenCalledOnce();
  frame.message('focus',7);
  expect(focus).not.toHaveBeenCalled();
  publishNotice.mock.calls[0][0].action.run();
  frame.message('focus',5);
  expect(focus).not.toHaveBeenCalled();
  frame.message('focus',7,'other');
  frame.message('focus',7);
  expect(focus.mock.calls).toEqual([[]]);
  frame.close();
});

it('only bridges revealPluginFile for views with an active user gesture and bounded path', async () => {
  const revealPluginFile = vi.fn(async () => true);
  let activeGesture = false;
  const openBridge = (surface: 'views' | 'settings' | 'slot') => {
    const lifecycle = new AbortController();
    const port = { close: vi.fn() } as unknown as MessagePort;
    const send = vi.fn();
    connectFrame(
      {
        surface,
        name: 'workbench',
        props: () => ({}),
        send,
        width: vi.fn(),
        fail: vi.fn(),
        gesture: () => activeGesture,
        sdk: { pluginId: 'demo', ui: { revealPluginFile } } as unknown as PluginUiSdk,
      },
      port,
      lifecycle.signal,
    );
    const req = (id: number, ...args: unknown[]) =>
      port.onmessage!(new MessageEvent('message', { data: { id, method: 'revealPluginFile', args } }));
    return { close: () => lifecycle.abort(), req, send };
  };

  const viewFrame = openBridge('views');
  const slotFrame = openBridge('slot');

  // Without user gesture -> denied fail-closed.
  viewFrame.req(1, '/tmp/data/plugins/demo/recordings/rec-1.mp4');
  await waitFor(() => expect(viewFrame.send).toHaveBeenCalledWith({ id: 1, result: false }));
  expect(revealPluginFile).not.toHaveBeenCalled();

  // With gesture on non-view surface -> denied fail-closed.
  activeGesture = true;
  slotFrame.req(2, '/tmp/data/plugins/demo/recordings/rec-1.mp4');
  await waitFor(() => expect(slotFrame.send).toHaveBeenCalledWith({ id: 2, result: false }));
  expect(revealPluginFile).not.toHaveBeenCalled();

  // With gesture + invalid path (control char) -> denied fail-closed.
  viewFrame.req(3, '/tmp/bad\0path.mp4');
  await waitFor(() => expect(viewFrame.send).toHaveBeenCalledWith({ id: 3, result: false }));
  expect(revealPluginFile).not.toHaveBeenCalled();

  // With gesture + valid path on views -> delegates to Host-bound sdk.ui.revealPluginFile.
  viewFrame.req(4, '/tmp/data/plugins/demo/recordings/rec-1.mp4');
  await waitFor(() => expect(viewFrame.send).toHaveBeenCalledWith({ id: 4, result: true }));
  expect(revealPluginFile).toHaveBeenCalledWith('/tmp/data/plugins/demo/recordings/rec-1.mp4');

  viewFrame.close();
  slotFrame.close();
});

it('routes current and legacy workflow notices through the authenticated workflow slot only', () => {
  const allowed = {surface:'slot',pluginId:'agistack.workflows',slot:'orchestration.workflows',name:'WorkflowPanel'} as const;
  for (const candidate of [
    allowed,
    {...allowed,surface:'views' as const},
    {...allowed,name:'OtherPanel'},
    {...allowed,slot:'header.actions'},
    {...allowed,pluginId:'unrelated'},
  ]) {
    const {pluginId,...binding} = candidate;
    const owner = candidate === allowed;
    const open = vi.fn(), navigate = vi.fn(), publishNotice = vi.fn();
    const port = { close:vi.fn() } as unknown as MessagePort;
    const lifecycle = new AbortController();
    const sdk = {pluginId,ui:{navigate,publishNotice}} as unknown as PluginUiSdk;
    connectFrame({...binding,sdk,props:()=>({open}),send:vi.fn(),width:vi.fn(),fail:vi.fn()},port,lifecycle.signal);
    const send = (method:string, value:unknown) =>
      port.onmessage!(new MessageEvent('message',{data:{method,args:[value]}}));
    const legacy = 'agistack.orchestration:schedules';
    send('publish',{id:'alert',title:'Check run',viewId:legacy});
    expect(publishNotice).toHaveBeenCalledWith(expect.objectContaining({viewId:owner ? 'host:workflows' : legacy}));
    send('navigate',legacy);
    send('navigate','host:workflows');
    send('navigate','host:plugins');
    send('navigate','agistack.orchestration:other');
    expect(open).toHaveBeenCalledTimes(owner ? 2 : 0);
    expect(navigate).not.toHaveBeenCalled();
    lifecycle.abort();
  }
});

it.each([
  ['agistack.skills-rules','workspace.resources'],
  ['agistack.browser','rightbar.tab.body'],
])('requires a gesture and the current settings callback for %s', (pluginId,slot)=>{
  const lifecycle = new AbortController();
  const port = {close:vi.fn()} as unknown as MessagePort;
  let active = false;
  const open = vi.fn();
  let props: {open?: () => void} = {open};
  connectFrame({
    surface:'slot',slot,name:'status',props:()=>props,gesture:()=>active,
    send:vi.fn(),width:vi.fn(),fail:vi.fn(),sdk:{pluginId,ui:{}} as PluginUiSdk,
  },port,lifecycle.signal);
  const request=()=>port.onmessage!(new MessageEvent('message',{data:{method:'open',args:[]}}));
  request();
  expect(open).not.toHaveBeenCalled();
  active=true;
  request();
  expect(open).toHaveBeenCalledTimes(1);
  props={};
  request();
  expect(open).toHaveBeenCalledTimes(1);
  lifecycle.abort();
});

it('invalidates the chat model after target writes only, including a lost acknowledgement', async () => {
  const { watchChatBindings } = await import('./editorChannel');
  const lifecycle = new AbortController();
  const refresh = vi.fn();
  watchChatBindings(lifecycle.signal,refresh);
  const port = { close: vi.fn() } as unknown as MessagePort;
  const fetch = vi.fn().mockResolvedValue({target:{mode:'cloud'}});
  const send = vi.fn();
  connectFrame({
    surface:'slot',name:'edge',props:()=>({}),send,width:vi.fn(),fail:vi.fn(),
    sdk:{pluginId:'agistack.cloud-edge',routes:{fetch}} as unknown as PluginUiSdk,
  },port,lifecycle.signal);
  const run = async (id:number,path:string,verb:string) => {
    port.onmessage!(new MessageEvent('message',{data:{id,method:'fetch',args:[id,path,verb]}}));
    await waitFor(()=>expect(send).toHaveBeenCalledTimes(id));
  };
  try {
    await run(1,'/sessions/one/target','GET');
    await run(2,'/sessions/one/other','PUT');
    expect(refresh).not.toHaveBeenCalled();
    await run(3,'/sessions/one/target','PUT');
    fetch.mockRejectedValueOnce(Error('offline'));
    await run(4,'/sessions/two/target','PUT');
    expect(refresh.mock.calls).toEqual([['executionChanged'],['executionChanged']]);
  } finally { lifecycle.abort(); }
});
