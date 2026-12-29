import type { HostRuntimeBridgeApi, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { ScheduleTab } from '@/host/layout/urlRouter';
import { principalPermission } from '@/host/principalPermission';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { RetainedView } from './retainedViews';

const tabs = {goals:{scheduleTab:'goals'},jobs:{scheduleTab:'jobs'},schedules:{scheduleTab:'schedules'}};
type Views = {schedule?:RetainedView; flow?:RetainedView};

// The host supplies a destination for the existing authenticated slot. A
// workflow package never receives a new view grant or the scheduler's SDK.
export function hasWorkflowSlot(assembly: UiAssemblyDto, principal: PrincipalDto | null) {
  const id = 'agistack.workflows';
  return principalPermission(principal,'agistack.workflows:read') &&
    assembly.active_plugins.includes(id) && !assembly.session_plugins?.includes(id) &&
    !!assembly.parallel_plugins?.includes(id) && assembly.slots.some(slot =>
      slot.plugin_id === id && slot.slot === 'orchestration.workflows' && slot.id === 'workflows' &&
      slot.renderer === 'client_module' && slot.export_name === 'WorkflowPanel' && !!slot.module_url);
}

// Each observer keeps its own lease, notification channel and React context.
// Only the selected guest mounts its controls. Changing the other plugin's
// availability must never reset a retained document or its active subscription.
export function ScheduleSurfaces({views:{schedule,flow},active,scheduleTab,makeSdk,onReconnect,openWorkflows}:{
  views:Views;
  active?:string;
  scheduleTab?:ScheduleTab;
  makeSdk:(id:string)=>PluginUiSdk;
  onReconnect:HostRuntimeBridgeApi['onReconnect'];
  openWorkflows:()=>void;
}) {
  const schedulesVisible = active === schedule?.view;
  const workflowsVisible = active === 'host:workflows';
  return <>
    {schedule && <div key={schedule.key} className="workspace-body" style={{display:schedulesVisible?'flex':'none'}}>
      <schedule.Component sdk={makeSdk(schedule.id)} params={tabs[scheduleTab ?? 'schedules']} onReconnect={onReconnect} viewMounted={schedulesVisible} />
    </div>}
    {flow && <div key={flow.key} className="workspace-body" style={{display:workflowsVisible?'flex':'none'}}>
      <flow.Component sdk={makeSdk(flow.id)} onReconnect={onReconnect} viewMounted={workflowsVisible} open={openWorkflows} />
    </div>}
  </>;
}
