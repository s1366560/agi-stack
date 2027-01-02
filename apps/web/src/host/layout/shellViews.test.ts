import { readFileSync } from 'node:fs';
import { parse } from 'smol-toml';
import { cleanup, renderHook, waitFor } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { PluginUiBindingSpec } from '@/generated/PluginUiBindingSpec';
import type { PluginUiViewDto } from '@/generated/PluginUiViewDto';
import { useClientModule } from '../useClientModule';
import { connectFrame } from '../frame/bridge';
import { agentGuest } from '../frame/agentGuest';
import type { GuestEnvironment } from '../frame/channel';
import { formatHostRoute, parseHostRoute, resolveRouteToViewId } from './urlRouter';
import { useShellViews } from './shellViews';

vi.mock('../useClientModule', () => ({
  useClientModule: vi.fn((_owner: string, url?: string) => url ? {component: () => null} : undefined),
}));
afterEach(() => { cleanup(); vi.unstubAllGlobals(); vi.clearAllMocks(); });

const agent = 'agistack.agent-runtime';
const bot = 'agistack.bot';
const rev = 'a'.repeat(64);
function publication(id:string, keys:string[], selected:string, entry?:string):UiAssemblyDto {
  const manifest = parse(readFileSync('../../plugins/' + id + '/agistack-plugin.toml','utf8'));
  const ui = manifest.ui as unknown as {binding:PluginUiBindingSpec;views:PluginUiViewDto[]};
  return {
    active_plugins:[id],parallel_plugins:[id],sandbox_plugins:[id],slots:[],commands:[],settings_sections:[],
    surface_bindings:{[id]:{...ui.binding,key:selected}},
    views:keys.map(key=>({plugin_id:id,plugin_name:id,full_view_id:id + ':' + key,
      view:{...ui.views[0],id:key},asset_url:null,
      module_url:entry ?? '/api/v1/plugins/' + id + '/assets/ui/client.mjs?rev=' + rev})),
  };
}

function serveLease(id:string, keys:string[], selected:string) {
  const uuid = crypto.randomUUID();
  const entry = '/api/v1/plugins/' + id + '/leases/' + uuid + '/modules/' + rev + '/ui/client.mjs';
  const assembly = publication(id,keys,selected,entry);
  let scope = '';
  vi.stubGlobal('fetch',vi.fn(async (_path:string, init:RequestInit) => {
    if (init.method === 'DELETE') return new Response(null,{status:204});
    if (init.body) scope = JSON.parse(String(init.body)).scope;
    return Response.json({scope,plugin_id:id,lease_id:uuid,entry,generation:'a',expires_at_ms:Date.now()+86_400_000,
      graph:{plugins:[{plugin_id:id,rev,sandbox:true,external_imports:[],entries:[entry]}]},assembly});
  }));
  return {entry,assembly};
}

function assertAgentBridge(key:string, keys:string[]) {
  const connect = vi.fn();
  vi.stubGlobal('ResizeObserver',class { observe() {} unobserve() {} disconnect() {} });
  vi.stubGlobal('WebSocket',class { static OPEN=1; constructor(){connect();} close() {} });
  const sdk = {pluginId:agent,ui:{},auth:{getPrincipal:()=>({tenant_id:'t',user_id:'u',permissions:['*']})}} as unknown as PluginUiSdk;
  const views = Object.fromEntries(keys.map(name=>[name,()=>null]));
  const module = {useAgentRuntime:vi.fn(),SessionActions:vi.fn(),useTimelinePreferences:vi.fn(),
    agistackUi:{ports:{version:1,bindings:{}},views}};
  for (const name of [key,...keys.filter(k=>k!==key)]) {
    const boot = {channel:'agent',surface:'views' as const,name,agentKey:key};
    const lifetime = new AbortController();
    const port = {close:vi.fn()} as unknown as MessagePort;
    connectFrame({...boot,sdk,props:()=>({}),send:vi.fn(),width:vi.fn(),fail:vi.fn()},port,lifetime.signal);
    port.onmessage!(new MessageEvent('message',{data:{id:1,method:'agentTransport',args:['connect',1]}}));
    const env = {sdk,boot,module,send:vi.fn(),request:vi.fn()} as unknown as GuestEnvironment;
    const extension = agentGuest(env,{} as NonNullable<Parameters<typeof agentGuest>[1]>);
    expect(!!extension.Component).toBe(name===key);
    expect(connect).toHaveBeenCalledTimes(name===key ? 1 : 0);
    lifetime.abort();
    connect.mockClear();
  }
}

for (const [id,oldKey,newKey] of [[agent,'chat','conversation'],[bot,'workspace','inbox']]) {
  for (const [keys,key] of [[[oldKey],oldKey],[[newKey],newKey],[[oldKey,newKey],oldKey],[[oldKey,newKey],newKey]] as [string[],string][]) {
    it('routes ' + id + ' to ' + key + ' among ' + keys.join(', '),async()=>{
      const {entry} = serveLease(id,keys,key);
      const full = id + ':' + key;
      const view = renderHook((assembly:UiAssemblyDto)=>useShellViews(assembly,null,'user',true,false,undefined,full),
        {initialProps:publication(id,keys,key)});
      const state = ()=>view.result.current;
      await waitFor(()=>expect(state().composition.status.find(row=>row.id===id)).toMatchObject({bound:true,denied:false}));
      expect(vi.mocked(useClientModule).mock.calls.some(([owner,url,name])=>owner===id && url===entry && name===key)).toBe(true);
      if (id===agent) {
        const {activeViewId,chatView,canvasViews,composition} = state();
        expect(chatView).toBe(full);
        expect(activeViewId).toBe(full);
        const chat = composition.bindings.chat!;
        expect(chat.view).toBe(full);
        assertAgentBridge(chat.key,keys);
        for (const activePluginView of canvasViews) {
          const path = formatHostRoute({chatView,activeViewId:activePluginView.full_view_id,activePluginView,
            pluginTab:'market',settingsOpen:false,settingsCategory:'general',activeSessionId:'s'});
          expect(path==='/chat/s').toBe(activePluginView.full_view_id===full);
          const route = parseHostRoute(path);
          expect(route?.kind==='view' && resolveRouteToViewId(route,canvasViews,false,chatView)).toBe(activePluginView.full_view_id);
        }
      } else {
        expect(state().overlay?.full_view_id).toBe(full);
        expect(state().composition.standalone?.view).toBe(full);
        expect(state().composition.bindings.standaloneView).toBe(full);
        expect(state().canvasViews.map(v=>v.view.id)).toEqual(keys.filter(k=>k!==key));
      }
      const next = key===oldKey ? newKey : oldKey;
      view.rerender(publication(id,keys.length===1 ? [next] : keys,next));
      expect(state().composition.pageUpdates).toContain(id);
      expect(id===agent ? state().chatView : state().overlay?.full_view_id).toBe(full);
    });
  }
}

it('withholds the Bot launcher from a session lease even if the selected key exists',async()=>{
  const {assembly} = serveLease(bot,['inbox'],'inbox');
  assembly.session_plugins=[bot];
  const view = renderHook(()=>useShellViews(publication(bot,['inbox'],'inbox'),null,'user',true,false));
  await waitFor(()=>expect(view.result.current.composition.status.find(row=>row.id===bot)).toMatchObject({denied:true,bound:false}));
  expect(view.result.current.composition.bindings.standaloneView).toBeNull();
});
