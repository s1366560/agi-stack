import type { FrameBoot } from './types';
import type { guestPage } from './guestPage';
import { Fragment, type ComponentType, type PropsWithChildren } from 'react';
import type { ClientUiContributions, HostRuntimeBridgeApi, PluginUiSdk } from '@agistack/plugin-ui-sdk';

// Old schedules packages ignore params and would silently show the creation
// form on a link to a goal. Keep the observer alive and offer an explicit exit.
export function unsupportedScheduleTab(boot: Pick<FrameBoot,'plugin'|'surface'|'name'|'props'>, ui?: ClientUiContributions) {
  if (boot.plugin !== 'agistack.orchestration' || boot.surface !== 'views' || boot.name !== 'schedules') return false;
  const tab = (boot.props.params as {scheduleTab?:unknown} | undefined)?.scheduleTab;
  return (tab === 'goals' || tab === 'jobs') &&
    (ui?.ports?.version !== 1 || ui.ports.bindings.ScheduleTabs !== 1);
}

/** Bind only the provider selected by the host. All provider state and
 * callbacks remain inside this document for the lifetime of the frame. */
export function guestProvider(ui:ClientUiContributions | undefined, name:string | undefined, sdk:PluginUiSdk, canOpen = false, page?:ReturnType<typeof guestPage>, viewId?:string) {
  const listeners = new Set<()=>void>();
  const reconnect = () => listeners.forEach(listener=>listener());
  const bindings = ui?.ports?.version === 1 && ui.ports.bindings;
  // Resolve only local exports from the same pinned module. A package cannot
  // select a host-side adapter, a privileged page bridge or a sibling view.
  const providers = ui?.ports?.viewProviders;
  const local = !name && viewId && providers && ui.views &&
    Object.hasOwn(ui.views, viewId) && Object.hasOwn(providers, viewId)
    ? providers[viewId] : undefined;
  const binding = name ?? local;
  if (ui?.provider || !binding || typeof binding !== 'string' || !bindings ||
      !Object.hasOwn(bindings,binding) || (!name && typeof bindings[binding] !== 'function')) {
    return {Provider:ui?.provider ?? Fragment,reconnect};
  }
  const hostRuntime: Pick<HostRuntimeBridgeApi,'notify'|'navigate'|'onReconnect'|'isViewAvailable'> = {
    notify:sdk.ui.notify, navigate:sdk.ui.navigate,
    isViewAvailable:id => name === 'SchedulesProvider'
      ? bindings.ScheduleTabs === 1 && id === 'agistack.orchestration:schedules/jobs'
      : canOpen && name === 'WorkflowProvider' &&
      (id === 'host:workflows' || id === 'agistack.orchestration:schedules'),
    onReconnect:listener=>{
      listeners.add(listener);
      return () => { listeners.delete(listener); };
    },
  };
  const Binding = bindings[binding] as ComponentType<PropsWithChildren<{sdk:PluginUiSdk;hostRuntime:typeof hostRuntime;page?:typeof page}>>;
  function Provider({children}:PropsWithChildren) {
    return <Binding sdk={sdk} hostRuntime={hostRuntime} page={name ? page : undefined}>{children}</Binding>;
  }
  return {Provider,reconnect};
}
