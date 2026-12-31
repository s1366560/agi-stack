import { useState } from 'react';
import { act,renderHook,waitFor } from '@testing-library/react';
import { describe, expect, it } from 'vitest';
import {
  formatHostRoute,
  parseHostRoute,
  resolveRouteToViewId, splitScheduleTarget, useHostUrlRouter,
} from '@/host/layout/urlRouter';
import type { UiAssemblyViewDto } from '@/generated/UiAssemblyViewDto';

function view(pluginId: string, id: string, title: string): UiAssemblyViewDto {
  return {
    plugin_id: pluginId,
    plugin_name: title,
    full_view_id: `${pluginId}:${id}`,
    view: {
      id,
      title,
      icon: 'box',
      renderer: 'client_module',
      entry: 'ui/client.mjs',
      order: 1,
    } as UiAssemblyViewDto['view'],
    module_url: null,
    asset_url: null,
  };
}

describe('Host URL router', () => {
  it('keeps change reviews separate from chats, including a chat named changes', () => {
    const changes = view('agistack.deliverables', 'changes', 'Changes');
    const route = formatHostRoute({activeViewId:changes.full_view_id, activePluginView:changes,
      activeSessionId:'s/2', pluginTab:'market', settingsOpen:false, settingsCategory:'general'});
    expect(route).toBe('/work/changes/s%2F2');
    expect(parseHostRoute(route)).toEqual({kind:'view', group:'work', tab:'changes', sessionId:'s/2'});
    expect(parseHostRoute('/chat/changes')).toMatchObject({tab:'chat', sessionId:'changes'});
  });

  it('resolves automation links only to the requested available surface', () => {
    const views = [view('agistack.orchestration','schedules','Schedules'), view('agistack.cloud-edge','cloud-edge-devices','Devices')];
    const resolve = (tab:string) => resolveRouteToViewId({kind:'view',group:'automations',tab}, views);
    expect(resolve('goals')).toBe(views[0].full_view_id + '/goals');
    expect(resolve('jobs')).toBe(views[0].full_view_id + '/jobs');
    expect(resolve('remote')).toBe(views[1].full_view_id);
    expect(resolve('workflows')).toBeUndefined();
    expect(resolve('cloud-edge-devices')).toBeUndefined();
  });

  it('round trips a versioned result without exposing content or file paths', () => {
    const chat=view('agistack.agent-runtime','chat','Chat');
    const route=formatHostRoute({activeViewId:chat.full_view_id,activePluginView:chat,activeSessionId:'s',resultId:'d-1',
      pluginTab:'installed',settingsOpen:false,settingsCategory:'general'});
    expect(route).toBe('/chat/s/results/d-1');
    expect(parseHostRoute(route)).toMatchObject({sessionId:'s',resultId:'d-1'});
    expect(parseHostRoute('/chat/s/results/..')).not.toHaveProperty('resultId');
  });

  it('parses all Mission Control routes including hash prefixes and encoded segments', () => {
    expect(parseHostRoute('#/chat/sess-42')).toEqual({
      kind: 'view',
      group: 'work',
      tab: 'chat',
      sessionId: 'sess-42',
    });
    expect(parseHostRoute('/automations/schedules')).toEqual({
      kind: 'view',
      group: 'automations',
      tab: 'schedules',
    });
    expect(parseHostRoute('#/environment/mcp')).toEqual({
      kind: 'view',
      group: 'environment',
      tab: 'mcp',
    });
    expect(parseHostRoute('#/insights/memory')).toEqual({
      kind: 'view',
      group: 'insights',
      tab: 'memory',
    });
    expect(parseHostRoute('#/plugins/market')).toEqual({
      kind: 'plugins',
      tab: 'market',
    });
    expect(parseHostRoute('#/settings/workspace')).toEqual({
      kind: 'settings',
      category: 'workspace',
    });
    expect(parseHostRoute('#/unknown/route')).toBeNull();
  });

  it('keeps workspace views separate from conversation names, even after reload', () => {
    const chat = view('agistack.agent-runtime', 'chat', 'Chat');
    const changes = view('agistack.deliverables', 'changes', 'Changes');
    const work = {...changes, view:{...changes.view,nav_group:'work'}};
    const format = (activePluginView:UiAssemblyViewDto) => formatHostRoute({
      activeViewId:activePluginView.full_view_id,activePluginView,activeSessionId:'changes',
      pluginTab:'installed',settingsOpen:false,settingsCategory:'general',
    });
    expect(format(chat)).toBe('/chat/changes');
    expect(format(work)).toBe('/work/changes/changes');
    const parsed = parseHostRoute('#' + format(work));
    expect(parsed).toEqual({kind:'view',group:'work',tab:'changes',sessionId:'changes'});
    if (parsed?.kind === 'view') expect(resolveRouteToViewId(parsed,[chat,work])).toBe(work.full_view_id);
  });

  it('round-trips only the selected settings instance through an encoded route', () => {
    const route = formatHostRoute({
      activeViewId:'host:plugins', pluginTab:'installed', settingsOpen:true,
      settingsCategory:'workspace', settingsViewId:'one:workspace-config',
    });
    expect(route).toBe('/settings/workspace/one%3Aworkspace-config');
    expect(parseHostRoute('#' + route)).toEqual({
      kind:'settings', category:'workspace', viewId:'one:workspace-config',
    });
  });

  it('formats active shell states and resolves view routes back to full view IDs', () => {
    const views = [
      view('agistack.agent-runtime', 'chat', 'Chat'),
      view('agistack.orchestration', 'schedules', 'Schedules'),
      view('agistack.mcp', 'mcp', 'MCP'),
      view('agistack.memory-graph', 'memory', 'Memory'),
    ];

    expect(
      formatHostRoute({
        activeViewId: 'agistack.agent-runtime:chat',
        activePluginView: views[0],
        activeSessionId: 's-1',
        pluginTab: 'installed',
        settingsOpen: false,
        settingsCategory: 'general',
      }),
    ).toBe('/chat/s-1');

    expect(
      formatHostRoute({
        activeViewId: 'agistack.orchestration:schedules',
        activePluginView: views[1],
        pluginTab: 'installed',
        settingsOpen: false,
        settingsCategory: 'general',
      }),
    ).toBe('/automations/schedules');

    expect(
      formatHostRoute({
        activeViewId: 'host:plugins',
        pluginTab: 'diagnostics',
        settingsOpen: false,
        settingsCategory: 'general',
      }),
    ).toBe('/plugins/diagnostics');

    expect(
      formatHostRoute({
        activeViewId: 'agistack.agent-runtime:chat',
        pluginTab: 'installed',
        settingsOpen: true,
        settingsCategory: 'workspace',
      }),
    ).toBe('/settings/workspace');

    expect(
      resolveRouteToViewId({ kind: 'view', group: 'environment', tab: 'mcp' }, views),
    ).toBe('agistack.mcp:mcp');
    expect(
      resolveRouteToViewId({ kind: 'view', group: 'insights' }, views),
    ).toBe('agistack.memory-graph:memory');
  });
});

it('restores the independent workflow destination without falling back to an unrelated automation', () => {
  const schedules=view('agistack.orchestration','schedules','Schedules');
  const route = {kind:'view',group:'automations',tab:'workflows'} as const;
  expect(resolveRouteToViewId(route,[schedules],true)).toBe('host:workflows');
  expect(resolveRouteToViewId(route,[],true)).toBe('host:workflows');
  expect(resolveRouteToViewId(route,[schedules],false)).toBeUndefined();
  expect(resolveRouteToViewId({...route,tab:'agistack.workflows:workflows'},[],true)).toBe('host:workflows');
  expect(resolveRouteToViewId({...route,tab:'schedules'},[schedules],true)).toBe(schedules.full_view_id);
  expect(resolveRouteToViewId({...route,tab:'missing'},[schedules],true)).toBeUndefined();
  expect(formatHostRoute({activeViewId:'host:workflows',pluginTab:'installed',settingsOpen:false,
    settingsCategory:'general'})).toBe('/automations/workflows');
});

it('opens only known schedule tabs under the original schedules URL', () => {
  const schedules = view('agistack.orchestration','schedules','Schedules');
  for(const tab of ['goals','jobs'] as const) {
    const hash = '/automations/schedules/' + tab;
    const target = 'agistack.orchestration:schedules/' + tab;
    const route = parseHostRoute('#'+hash);
    if(route?.kind !== 'view') throw Error('schedule route expected');
    expect(resolveRouteToViewId(route,[schedules])).toBe(target);
    expect(resolveRouteToViewId(route,[],true)).toBeUndefined();
    expect(resolveRouteToViewId(route,[{...schedules,plugin_id:'vendor',full_view_id:'vendor:schedules'}])).toBeUndefined();
    expect(formatHostRoute({activeViewId:schedules.full_view_id,activePluginView:schedules,scheduleTab:tab,
      pluginTab:'installed',settingsOpen:false,settingsCategory:'general'})).toBe(hash);
  }
  expect(parseHostRoute('#/automations/schedules/missing')).toBeNull();
  expect(parseHostRoute('#/automations/schedules/goals/other')).toBeNull();
});

it('restores the original schedule tab across browser back and forward without changing the owning view', async () => {
  const original = location.href;
  const state = history.state;
  const schedules = view('agistack.orchestration','schedules','Schedules');
  const root = schedules.full_view_id;
  history.replaceState(null,'','#/automations/schedules/goals');
  const shell = renderHook(()=>{
    const [target,select] = useState(root);
    const {canvas,scheduleTab} = splitScheduleTarget(target);
    useHostUrlRouter({
      activeViewId:canvas!,scheduleTab,activePluginView:canvas===root?schedules:undefined,
      canvasViews:[schedules],pluginTab:'installed',settingsOpen:false,settingsCategory:'general',
      onApplyRoute:route=>{
        if (route.kind !== 'view') return;
        const next = resolveRouteToViewId(route,[schedules],true);
        if (next) select(next);
      },
    });
    return {target,select};
  });
  try {
    expect(shell.result.current.target).toBe(root + '/goals');
    act(()=>shell.result.current.select(root + '/jobs'));
    expect(location.hash).toBe('#/automations/schedules/jobs');
    act(()=>shell.result.current.select('host:workflows'));
    expect(location.hash).toBe('#/automations/workflows');
    for (const destination of [root+'/jobs',root+'/goals']) {
      history.back();
      await waitFor(()=>expect(shell.result.current.target).toBe(destination));
    }
    history.forward();
    await waitFor(()=>expect(shell.result.current.target).toBe(root+'/jobs'));
  } finally {
    shell.unmount();
    history.replaceState(state,'',original);
  }
});
