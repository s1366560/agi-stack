import { afterEach, expect, it, vi } from 'vitest';
import { cleanup, fireEvent, render, screen } from '@testing-library/react';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import { ScheduleSurfaces, hasWorkflowSlot } from './ScheduleSurfaces';

afterEach(cleanup);

it('keeps both observers alive but mounts only the requested editor, even with Workflows alone', () => {
  const open = vi.fn();
  const makeSdk = (pluginId:string) => ({pluginId,ui:{navigate:vi.fn()}} as unknown as PluginUiSdk);
  const schedule = {id:'agistack.orchestration',view:'agistack.orchestration:schedules',key:'s',
    Component: ({viewMounted}:Record<string,unknown>) => <div data-testid="schedule">{String(viewMounted)}</div>};
  const flow = {id:'agistack.workflows',view:'agistack.workflows:workflows',key:'w',
    Component: ({viewMounted,open}:Record<string,unknown>) => <button data-testid="observer"
      disabled={typeof open !== 'function'} onClick={()=>(open as ()=>void)()}>{String(viewMounted)}</button>};
  const tree = (active:string, enabled=true) => <ScheduleSurfaces views={{schedule:enabled?schedule:undefined,flow}}
    active={active} makeSdk={makeSdk} onReconnect={undefined} navigate={open} />;
  const app = render(tree('other'));
  const observer = screen.getByTestId('observer');
  const scheduler = screen.getByTestId('schedule');
  expect(observer).not.toBeVisible();
  expect(observer).toHaveTextContent('false');
  app.rerender(tree(schedule.view));
  expect(scheduler).toBeVisible();
  const selected = screen.getByRole('tab',{name:'Schedules',selected:true});
  fireEvent.keyDown(selected, { key:'ArrowRight' });
  expect(screen.getByRole('tab',{name:'Background Jobs'})).toHaveFocus();
  expect(open).toHaveBeenCalledWith(schedule.view + '/jobs');
  fireEvent.keyDown(document.activeElement!, { key:'End' });
  expect(open).toHaveBeenLastCalledWith('host:workflows');
  open.mockClear();
  expect(scheduler).toHaveTextContent('true');
  expect(observer).not.toBeVisible();
  expect(observer).toHaveTextContent('false');
  app.rerender(tree('host:workflows'));
  expect(screen.getByRole('tab',{name:'Workflows',selected:true})).toHaveFocus();
  expect(observer).toBeVisible();
  expect(observer).toHaveTextContent('true');
  expect(scheduler).toHaveTextContent('false');
  expect(scheduler).not.toBeVisible();
  app.rerender(tree('host:workflows',false));
  expect(screen.queryByRole('tablist')).toBeNull();
  expect(screen.getByTestId('observer')).toBe(observer);
  expect(observer).toBeVisible();
  observer.click();
  expect(open).toHaveBeenCalledOnce();
  expect(screen.queryByTestId('schedule')).toBeNull();
  app.rerender(tree('other',false));
  expect(observer).not.toBeVisible();
  expect(observer).toBeEnabled();
});

it('does not advertise the workflow page without an authorized page slot', () => {
  const id='agistack.workflows';
  const slot={plugin_id:id,slot:'orchestration.workflows',id:'workflows',export_name:'WorkflowPanel',
    renderer:'client_module',module_url:'/modules/workflows'};
  const full = {slots:[slot],active_plugins:[id],parallel_plugins:[id]} as unknown as UiAssemblyDto;
  const viewer={tenant_id:'t',user_id:'u',email:'',role:'viewer',permissions:['agistack.workflows:read'],auth_method:'jwt'};
  expect(hasWorkflowSlot(full,viewer)).toBe(true);
  const signed: UiAssemblyDto = {
    ...full, sandbox_plugins:[id],
    surface_bindings:{[id]:{version:1,role:'workflows',target:'slot',slot:slot.slot,key:'editor',provider:'WorkflowProvider'}},
    slots:[{...full.slots[0],id:'editor',entry:'ui/client.mjs',module_url:'/api/v1/plugins/'+id+'/assets/ui/client.mjs'}],
  };
  expect(hasWorkflowSlot(signed,viewer)).toBe(true);
  expect(hasWorkflowSlot({...signed,slots:full.slots},viewer)).toBe(false);
  expect(hasWorkflowSlot({...signed,sandbox_plugins:[]},viewer)).toBe(false);
  expect(hasWorkflowSlot(signed,null)).toBe(false);
  expect(hasWorkflowSlot(full,null)).toBe(false);
  expect(hasWorkflowSlot(full,{...viewer,permissions:['agistack.workflows:write']})).toBe(false);
  expect(hasWorkflowSlot(full,{...viewer,permissions:[],auth_method:'local_ipc'})).toBe(true);
  for (const patch of [
    {active_plugins:[]}, {parallel_plugins:[]}, {session_plugins:[id]}, {slots:[]},
    {slots:[{...slot,module_url:null}]}, {slots:[{...slot,plugin_id:'unrelated'}]},
  ]) expect(hasWorkflowSlot({...full,...patch} as UiAssemblyDto,viewer)).toBe(false);
});
