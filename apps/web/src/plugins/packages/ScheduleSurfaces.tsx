import { useMemo, type KeyboardEvent } from 'react';
import type { HostRuntimeBridgeApi, PluginUiSdk } from '@agistack/plugin-ui-sdk';
import { useI18n } from '@/i18n/localeRuntime';
import type { ScheduleTab } from '@/host/layout/urlRouter';
import { isAllowedPluginModuleUrl } from '@/host/clientBootGraph';
import { resolveSurface, surfaceSlot } from './surfacePolicy';
import { principalPermission } from '@/host/principalPermission';
import type { PrincipalDto } from '@/generated/PrincipalDto';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { RetainedView } from './retainedViews';

const tabs = {goals:{scheduleTab:'goals'},jobs:{scheduleTab:'jobs'},schedules:{scheduleTab:'schedules'}};
type Views = {schedule?:RetainedView; flow?:RetainedView};

// The host supplies a destination for the existing authenticated slot. A
// workflow package never receives a new view grant or the scheduler's SDK.
export function hasWorkflowSlot(assembly: UiAssemblyDto, principal: PrincipalDto | null) {
  const {owner:id,legacy} = resolveSurface(assembly,'workflows');
  return principalPermission(principal,'agistack.workflows:read') &&
    assembly.active_plugins.includes(id) && !assembly.session_plugins?.includes(id) &&
    !!assembly.parallel_plugins?.includes(id) && assembly.slots.some(slot =>
      surfaceSlot(assembly,'workflows',slot) && !!slot.module_url &&
      (legacy ? slot.export_name === 'WorkflowPanel' : !!slot.entry && isAllowedPluginModuleUrl(slot.module_url,id)));
}

// Each observer keeps its own lease, notification channel and React context.
// Only the selected guest mounts its controls. Changing the other plugin's
// availability must never reset a retained document or its active subscription.
export function ScheduleSurfaces({views:{schedule,flow},active,scheduleTab,makeSdk,onReconnect,navigate}:{
  views:Views;
  active?:string;
  scheduleTab?:ScheduleTab;
  makeSdk:(id:string)=>PluginUiSdk;
  onReconnect:HostRuntimeBridgeApi['onReconnect'];
  navigate:(target:string)=>void;
}) {
  const { t } = useI18n();
  const schedulesVisible = !!schedule && active === schedule.view;
  const workflowsVisible = !!flow && active === 'host:workflows';
  const combined = !!schedule && !!flow;
  const params = useMemo(() => {
    const tab = tabs[scheduleTab ?? 'schedules'];
    return combined ? {...tab, combinedTabs:true} : tab;
  }, [scheduleTab, combined]);

  const current = schedulesVisible && scheduleTab ? schedule.view + '/' + scheduleTab : active;
  return <div className="workspace-body" style={{display: schedulesVisible || workflowsVisible ? 'flex' : 'none'}}>
    {combined && <div role="tablist" aria-label={t('shell.automationsCenter')} className="segmented-control"
      onKeyDown={moveTab} style={{display:'flex',flexWrap:'wrap'}}>
      {[
        [schedule.view, 'shell.view.agistack.orchestration:schedules'],
        [schedule.view + '/jobs', 'shell.jobs'],
        [schedule.view + '/goals', 'shell.goals'],
        ['host:workflows', 'shell.workflows'],
      ].map(([id, label]) => (
        <button type="button" role="tab" key={id} aria-selected={id === current} style={{flex:'1 0 auto'}}
          tabIndex={id === current ? 0 : -1} className={id === current ? 'active' : ''}
          onClick={() => navigate(id)}>{t(label)}</button>
      ))}
    </div>}
    {schedule && <div key={schedule.key} style={{display:schedulesVisible?'contents':'none'}}>
      <schedule.Component sdk={makeSdk(schedule.id)} params={params} onReconnect={onReconnect} viewMounted={schedulesVisible} />
    </div>}
    {flow && <div key={flow.key} style={{display:workflowsVisible?'contents':'none'}}>
      <flow.Component sdk={makeSdk(flow.id)} onReconnect={onReconnect} viewMounted={workflowsVisible} open={() => navigate('host:workflows')} />
    </div>}
  </div>;
}

function moveTab(event: KeyboardEvent<HTMLDivElement>) {
  const buttons = Array.from(event.currentTarget.querySelectorAll('button'));
  const index = buttons.findIndex(button => button === event.target);
  if (index < 0) return;
  const count = buttons.length;
  const target = event.key === 'Home' ? 0 : event.key === 'End' ? count - 1 :
    event.key === 'ArrowLeft' ? (index + count - 1) % count :
    event.key === 'ArrowRight' ? (index + 1) % count : undefined;
  if (target === undefined) return;
  event.preventDefault();
  buttons[target].focus();
  buttons[target].click();
}
