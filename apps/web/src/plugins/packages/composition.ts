import { createContext, useContext, useMemo, useState, type ComponentType } from 'react';
import { agentSurface } from '@/host/frame/agentSurface';
import { workspacePorts } from './WorkspaceProvider';
import { planSurfaces } from './PlanSurfaces';
import { tabMessages, retainedView, type RetainedView, useChangesView } from './retainedViews';
import type { PackageMessages } from './translations';
import { navigationAssembly } from './navigationAssembly';
import { useSurface } from './surfaceBindings';
import { useViewPages } from './viewPages';
import { settingsModuleUrl } from '@/host/settings/catalog';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { UiLeaseDto } from '@/generated/UiLeaseDto';
import type { ClientPluginProviderProps } from '@agistack/plugin-ui-sdk';

export type Bindings = {
  messages?: PackageMessages;
  runtimes?: ReadonlyMap<string,ClientPluginProviderProps['hostRuntime']>;
  pages?: ReadonlyMap<string,UiLeaseDto>;
  viewPages?: ReadonlyMap<string,UiLeaseDto>;
  pageOwners?: ReadonlySet<string>;
  embedded?: Pick<ClientPluginProviderProps,'sdk'>;
  chat?: ReturnType<typeof agentSurface>;
  standaloneView?: string | null;
  agent?: typeof import('@agistack/agent-runtime-ui').agistackUi.ports.bindings;
  plan?: ReturnType<typeof planSurfaces> | typeof import('@agistack/plan-todo-ui').agistackUi.ports.bindings;
  workspace?: ReturnType<typeof workspacePorts> | typeof import('@agistack/dev-workspace-ui').agistackUi.ports.bindings;
  modelSelector?: ComponentType<{sdk:ClientPluginProviderProps['sdk'];onOpenModelsSettings?:()=>void}>;
  deliverables?: Pick<typeof import('@agistack/deliverables-ui').agistackUi.ports.bindings, 'useDeliverablesHydration'>;
  openSkills?: () => void;
  openBrowserSettings?: () => void;
  workflowSdk?: ClientPluginProviderProps['sdk'];
  skillsSdk?: ClientPluginProviderProps['sdk'];
  cloudEdgeSdk?: ClientPluginProviderProps['sdk'];
  mcpSdk?: ClientPluginProviderProps['sdk'];
};

const Context = createContext<Bindings>({});
export const PackageBindings = Context.Provider;
export const usePackageBindings = () => useContext(Context);

export function usePackageComposition(
  assembly: UiAssemblyDto,
  session: string | null = null,
  authority?: string,
  activeView?: string,
  overlay?: string,
  workflowsEnabled = true,
) {
  const a = useSurface(assembly, session, authority, 'chat');
  const w = useSurface(assembly, session, authority, 'workspace');
  const l = useSurface(assembly, session, authority, 'model-selector');
  const d = useSurface(assembly, session, authority, 'changes');
  const m = useSurface(assembly, session, authority, 'connections');
  const s = useSurface(assembly, session, authority, 'resources');
  const flow = useSurface(assembly, session, authority, 'workflows', workflowsEnabled);
  const schedule = useSurface(assembly, session, authority, 'schedules');
  const team = useSurface(assembly, session, authority, 'team');
  const assistant = useSurface(assembly, session, authority, 'standalone');
  const p = useSurface(assembly, session, authority, 'plan');
  const scheduleViews = {
    schedule:retainedView(schedule,schedule.key),
    flow:retainedView(flow,flow.key),
  };
  const changes = useChangesView(d.loaded?.component ? d.lease : undefined);
  const retained = [
    retainedView(team,team.key),
    retainedView(d,d.key,{mountWhenVisible:true,props:changes.props}),
  ].filter((view):view is RetainedView => !!view);
  const bot = assistant.loaded?.component;
  const standalone = retainedView(assistant,assistant.key);
  const workflows = flow.loaded?.component;

  const [planLabels,setPlanLabels] = useState<{entry:unknown;labels:ReturnType<typeof tabMessages>}>();
  const plan = useMemo(()=>{
    const entry = p.loaded?.component;
    const catalog = p.lease ?? {plugin_id:p.id,assembly};
    return planSurfaces(entry,input=>setPlanLabels({entry,labels:tabMessages(catalog,input)}));
  },[p.loaded?.component,p.lease]);
  const [workspaceLabels,setWorkspaceLabels] = useState<{entry:unknown;labels:ReturnType<typeof tabMessages>}>();
  const workspace = useMemo(()=>{
    const entry = w.loaded?.component;
    const catalog = w.lease ?? {plugin_id:w.id,assembly};
    return workspacePorts(entry,input=>setWorkspaceLabels({entry,labels:tabMessages(catalog,input)}));
  },[w.loaded?.component,w.lease]);
  if (workspace && w.lease) retained.push({id:w.id,view:w.id+':'+w.key,key:w.lease.lease_id,mountWhenVisible:true,Component:workspace.Terminal});
  // Agent boot creates a session immediately when it has no workspace port.
  // A pending authorized workspace owns the unsent draft, so wait for that
  // module before mounting Agent. Profiles without a workspace boot normally.
  const waitingForWorkspace = w.active && !workspace && (!w.denied || !!w.entry);
  const frame = useMemo(()=>agentSurface(a.loaded?.component,a.key),[a.loaded?.component,a.key]);
  const chat = waitingForWorkspace ? undefined : frame;
  const agentEntry = waitingForWorkspace && frame ? { ...a, loaded: undefined, blockedBy: w.id } : a;
  const llm = l.loaded?.component as Bindings['modelSelector'];
  const deliverables = changes.hydration;
  const skills = s.loaded?.component;
  // A lease carries the pinned module and slots. Settings authorization stays
  // in the live assembly. Do not introduce a newer editor into a pinned slot.
  const skillsSettings = useMemo(() => {
    if (!s.lease) return;
    const version = s.lease.graph.plugins.find(item => item.plugin_id === s.id)?.rev;
    const owner = assembly.settings_sections.find(item => item.plugin_id === s.id);
    const url = settingsModuleUrl(owner);
    if (!version || !url?.endsWith('?rev=' + version)) return;
    return owner?.settings_view;
  }, [s.lease]);
  const mcp = m.loaded?.component;
  const sources = useMemo(() => ({ session: chat?.activeSession, workspace: workspace?.workspaceScope }),
    [chat, workspace]);
  const providers = ([
    [agentEntry,chat], [w,workspace], [l,llm], [d,deliverables], [m,mcp], [p,plan], [s,skills],
    [flow,workflows], [schedule,schedule.loaded?.component], [team,team.loaded?.component], [assistant,bot],
  ] as const).map(([entry, module]) => ({...entry, bound: !!module}));
  const { views, viewPages } = useViewPages(assembly, providers, authority, activeView, overlay);
  const status = [...providers, ...views];
  const unbound = status.filter(({ active, bound }) => active && !bound);
  const unavailable = unbound.filter(item => !item.backendOnly);
  const { pages, pageOwners } = useMemo(() => {
    const live = new Map<string,UiLeaseDto>();
    const pageOwners = new Set<string>();
    for (const { page, bound, id, lease } of providers) {
      if (!page) continue;
      pageOwners.add(id);
      if (bound && lease) live.set(id,lease);
    }
    for (const lease of viewPages.values()) {
      if (!live.has(lease.plugin_id)) live.set(lease.plugin_id, lease);
    }
    return { pages: live, pageOwners };
  }, [a.page,a.lease,chat,l.page,l.lease,llm,w.page,w.lease,workspace,d.page,d.lease,deliverables,
    m.page,m.lease,mcp,s.page,s.lease,skills,flow.page,flow.lease,workflows,schedule.page,schedule.lease,schedule.loaded?.component,
    team.page,team.lease,team.loaded?.component,assistant.page,assistant.lease,bot,viewPages]);
  const generations = useMemo(() => {
    if (!pages.size) return assembly.plugin_generations;
    const values = {...assembly.plugin_generations};
    pages.forEach((lease,id)=>{ values[id]=lease.generation; });
    return values;
  },[pages,assembly.plugin_generations]);
  const standaloneView = assistant.active && !assistant.denied ? assistant.id + ':' + assistant.key : null;
  const bindings = useMemo(() => ({
    standaloneView, chat, workspace, modelSelector:llm, deliverables, plan, pages, viewPages, pageOwners,
    messages: {
      [w.id]: workspace && w.loaded?.messages,
      [p.id]: plan && p.loaded?.messages,
    },
  }), [standaloneView, chat, workspace, llm, deliverables, plan, pages, viewPages, pageOwners,
    w.loaded?.messages, p.loaded?.messages]);
  const labels = planLabels && planLabels.entry === p.loaded?.component ? planLabels.labels : undefined;
  const tabWorkspace = workspaceLabels && workspaceLabels.entry === w.loaded?.component ? workspaceLabels.labels : undefined;
  const tabLabels = useMemo(()=>({...bindings.messages,[w.id]:tabWorkspace,[d.id]:changes.labels,[p.id]:labels}),
    [bindings.messages,d.id,changes.labels,p.id,labels,w.id,tabWorkspace]);
  const sections = assembly.settings_sections.filter(section => {
    const owner = providers.find(row => row.id === section.plugin_id && row.page);
    if (!owner) return true;
    const view = section.settings_view;
    if (!pages.has(owner.id) || !view || view.entry !== owner.entry || !settingsModuleUrl(section)) return false;
    // A release may add Settings at the existing slot URL while an open
    // page still runs the previous module. Keep its slot and lease intact.
    if (!owner.viaSlot) return true;
    if (owner.id === s.id) return skillsSettings?.id === view.id && skillsSettings.entry === view.entry;
    return false;
  });
  // A session module can load, fail or change without rebuilding the shell's
  // provider tree. Its ports remain empty until the module is authorized.
  // A separate view can be pending or denied while its pinned provider is
  // still usable. Only the destination view is blocked in that case.
  const blocked = unbound.filter(item => !item.scoped &&
    !('fullViewId' in item && pageOwners.has(item.id) && pages.has(item.id))).map(item => item.id).join(',');
  const visible = useMemo(() => {
    const hidden = new Set(blocked.split(','));
    return assembly.active_plugins.filter(id => !hidden.has(id));
  }, [assembly.active_plugins, blocked]);
  // This optional provider wraps only its selector. Adding or losing the model
  // capability must not tear down the agent transport and the rest of the UI.
  const embedded = llm ? l.id : undefined;
  const pageUpdates = Array.from(new Set(status.filter(item => item.bound && item.pageUpdate).map(item => item.id)));
  const navigation = useMemo(() => navigationAssembly(assembly, a.denied ? undefined : a.lease,
    assistant.denied ? undefined : assistant.lease), [assembly,a.denied,a.lease,assistant.denied,assistant.lease]);
  return { navigation, bindings, tabLabels, visible, pages, retained, standalone, scheduleViews, embedded, generations, sections, sources, unavailable, status,
    pageUpdates,
    sessionEntries:providers.filter(item => item.scoped).map(item=>({...item,
      controller:item.id === p.id ? plan?.PlanProvider : undefined})) };
}
