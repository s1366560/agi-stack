import { workspaceScope } from '@agistack/dev-workspace-ui/runtime';
import { createPluginUiSdk } from '../PluginUiSdk';
import { SlotHost as PluginOutlet, PluginSdkProvider, usePluginSdk, type PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { PluginSurface } from '../PluginSurface';
import { act, cleanup, render, renderHook, screen } from '@testing-library/react';
import { afterEach, expect, it, vi } from 'vitest';
import type { RightbarLayoutProps } from '@agistack/plugin-ui-sdk';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import { SlotHost, SlotRegistry, SlotRegistryProvider } from '@/slots/SlotRegistry';
import type { UiAssemblySlotDto } from '@/generated/UiAssemblySlotDto';
import { catalog, scopedNavigation } from './assembly';
import { useRightbar } from './useRightbar';

const tab = (plugin: string): UiAssemblySlotDto => ({
  plugin_id: plugin, slot: 'rightbar.tab.body', id: 'preview', title: plugin, description: '', order: 5,
  entry: 'ui/client.mjs', export_name: 'Preview', scope: 'session', renderer: 'client_module',
  asset_url: null, badge: null, action_event: null, action_view: null, match_key: null,
  module_url: '/api/v1/plugins/' + plugin + '/assets/ui/client.mjs?rev=' + 'a'.repeat(64),
  tab: { icon: 'files', multiple: true, keep_mounted: false, locations: ['right'], default_location: 'right' },
});
afterEach(cleanup);

it('keeps the layout bound without exposing empty regions and rechecks both toggles on changes', () => {
  const base = tab('one');
  const root = { ...base, scope:'root' as const, tab:undefined, slot:'workspace.rightbar' };
  const bottom = { ...root, id:'bottom', slot:'workspace.bottom' };
  const tool = tab('two');
  const hook = renderHook(({items}:{items:UiAssemblySlotDto[]}) =>
    useRightbar({slots:[root,bottom,...items]} as UiAssemblyDto,['one','two'],'cloud',null,'current',false),
    {initialProps:{items:[] as UiAssemblySlotDto[]}});
  const controller = hook.result.current.controller;
  if (!controller) throw Error('missing layout controller');
  const props: RightbarLayoutProps = controller.props.props;
  const nav = { toggleRightbar:vi.fn(),toggleBottom:vi.fn(),openTab:vi.fn(),openResource:vi.fn(),
    closeTab:vi.fn(),focusTab:vi.fn(),moveTab:vi.fn() };
  const size = {expanded:true,fullscreen:true,width:490,bottomHeight:183};
  act(() => {
    props.bind(nav);
    props.present(size);
  });
  expect(hook.result.current.available).toBe(false);
  expect(hook.result.current.toggleBottom).toBeUndefined();
  expect(hook.result.current.state).toMatchObject({expanded:false,fullscreen:false,bottomHeight:0});
  hook.result.current.toggle();
  expect(nav.toggleRightbar).not.toHaveBeenCalled();
  act(()=>props.present({...size, expanded:false, fullscreen:false, bottomHeight:0}));
  hook.rerender({items:[tool]});
  expect(hook.result.current.available).toBe(true);
  expect(hook.result.current.state.expanded).toBe(false);
  expect(hook.result.current.toggleBottom).toBeUndefined();
  hook.result.current.toggle();
  expect(nav.toggleRightbar).toHaveBeenCalledOnce();
  hook.rerender({items:[{...tool,tab:{...tool.tab!,locations:['bottom'],default_location:'bottom'}}]});
  expect(hook.result.current.available).toBe(false);
  const toggle = hook.result.current.toggleBottom;
  toggle?.();
  expect(nav.toggleBottom).toHaveBeenCalledOnce();
  hook.rerender({items:[]});
  toggle?.();
  expect(nav.toggleBottom).toHaveBeenCalledOnce();
  act(()=>props.present({...size,recoverBottom:true}));
  expect(hook.result.current.state).toMatchObject({expanded:false,fullscreen:false,bottomHeight:183});
  expect(hook.result.current.toggleBottom).toBeDefined();
  act(()=>props.present({...size,recoverRight:true}));
  expect(hook.result.current.state).toMatchObject({expanded:true,fullscreen:true,bottomHeight:0});
  expect(hook.result.current.available).toBe(true);
  expect(hook.result.current.toggleBottom).toBeUndefined();
});

it('assembles only current, visible modules and never merges different publishers by local id', () => {
  const a = tab('one');
  const b = tab('two');
  const root = { ...a, slot: 'workspace.rightbar', scope: 'root' as const, tab: undefined };
  const slots = [a, b, root, { ...a, id: 'bad', module_url: b.module_url }, tab('disabled')];
  expect(catalog(slots, ['one','two'], null, s => s).entries).toEqual([]);
  const model = catalog(slots, ['one','two'], 's', s => s);
  expect(model.root).toEqual(root);
  expect(model.entries.map(e => e.id)).toEqual(['one:preview','two:preview']);
  expect(catalog(slots, ['two'], 's', s => s).root).toBeUndefined();
});

it('renders only the authorized owner and revision, even for a competing wildcard or dynamic slot', () => {
  const registry = new SlotRegistry();
  const slot = 'rightbar.tab.body';
  registry.defineSlot(slot, 'keyed');
  const own = {id:'plugin-slot:one:preview', pluginId:'one', rev:'r1'};
  registry.register(slot, { ...own, pluginId:'two', id:'bad', matchKey:'*', render: () => 'leaked' });
  registry.register(slot, { ...own, boundSessionId:'s', render: () => 'intercepted' });
  registry.register(slot, { ...own, render: () => 'safe' });
  const tree = (rev:string) => <SlotRegistryProvider registry={registry}>
    <SlotHost name={slot} only={{...own, rev}} props={{sessionId:'s'}} />
  </SlotRegistryProvider>;
  const view = render(tree('r1'));
  expect(screen.getByText('safe')).toBeVisible();
  view.rerender(tree('r2'));
  expect(view.container.textContent).toBe('');
});

it('limits plugin navigation to its own contributions and the current session and SDK lifetime', () => {
  const opened: string[] = [];
  const signal = new AbortController();
  let session = 'one';
  const api = scopedNavigation('demo', () => session, signal.signal, () => ({
    sessionId: 'one', nav: {
      openTab: ({entryId}) => { opened.push(entryId); return 'example'; },
      openResource: () => undefined, toggleBottom() {}, toggleRightbar() {}, closeTab() {}, focusTab() {}, moveTab() {},
    },
  }));
  api.openTab({entryId:'other:file'});
  api.openTab({entryId:'demo:file'});
  session = 'two';
  api.openTab({entryId:'demo:file'});
  session = 'one';
  signal.abort();
  api.openTab({entryId:'demo:file'});
  expect(opened).toEqual(['demo:file']);
});

it('keeps host layout mounts private when a plugin requests an outlet with forged props', () => {
  const registry = new SlotRegistry();
  const slot = 'workspace.rightbar';
  registry.register(slot, { id: 'plugin-slot:one:preview', pluginId: 'one', render: () => 'intercepted' });
  render(<SlotRegistryProvider registry={registry}><PluginSurface>
    <PluginOutlet name={slot} props={{ sessionId: 'other' }} fallback="not accessible" />
  </PluginSurface></SlotRegistryProvider>);
  expect(screen.getByText('not accessible')).toBeVisible();
});

it('revokes navigation from retired slot callbacks even if the user returns to the same session', async () => {
  let sessionId = 'a';
  const calls: string[] = [];
  const sdk = createPluginUiSdk('agistack.dev-workspace', {
    getPrincipal: () => null, getActivePlugins: () => ['agistack.dev-workspace'],
    navigate() {}, notify() {},
    sources: { workspace: workspaceScope, session: {
      subscribe: () => () => {},
      getWorkspaceSummary: () => undefined,
      getSnapshot: () => ({ sessionId, projections: {}, teamTasks: [] }),
    } },
    readNavigation: () => ({ sessionId, nav: {
      openTab: () => { calls.push(sessionId); return 'tab'; },
      openResource: () => { calls.push(sessionId); return 'resource'; },
      toggleRightbar() {}, toggleBottom() {}, moveTab() {}, focusTab() {}, closeTab() {},
    } }),
  });
  let mounted!: PluginUiSdk;
  function Capture() {
    mounted = usePluginSdk();
    return null;
  }
  const tree = () => <PluginSdkProvider sdk={sdk} sessionId={sessionId}><Capture /></PluginSdkProvider>;
  const view = render(tree());
  const retired = mounted;
  const spec = { entryId: 'agistack.dev-workspace:files' };
  retired.rightbar?.openTab(spec);
  sessionId = 'b';
  view.rerender(tree());
  retired.rightbar?.openTab(spec);
  mounted.rightbar?.openTab(spec);
  sessionId = 'a';
  view.rerender(tree());
  retired.rightbar?.openTab(spec);
  expect(calls).toEqual(['a', 'b']);
  await expect(retired.commands.execute('workspace.openFile', { path: 'old' })).rejects.toThrow();
  await mounted.commands.execute('workspace.openFile', { path: 'current' });
  expect(calls).toEqual(['a', 'b', 'a']);
});

it('resolves a tab title and description from its owner without letting other packages rename it', () => {
  const key = 'rightbar.tab.plan';
  const slots = ['one','two'].map(id => ({ ...tab(id), title:key, description:'rightbar.description.plan' }));
  const messages = {
    one: { en: { [key]:'Plan', 'rightbar.description.plan':'Review' }, 'zh-CN': { [key]:'计划' } },
    two: { en: { [key]:'Other' } },
  };
  const entries = catalog(slots,['one','two'],'s',k => k, messages, 'zh-CN').entries;
  expect(entries[0]).toMatchObject({title:'计划',description:'Review'});
  expect(entries[1]).toMatchObject({title:'Other',description:'rightbar.description.plan'});
  expect(catalog(slots,['one'],'s',k => k, {}, 'en').entries[0].title).toBe(key);
});
