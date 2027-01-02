import { resolveSurface, type Role } from './surfacePolicy';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import { composerSlot } from '@/host/frame/composerPopup';
import { isStandalone } from '@/host/isStandalone';
import { IncompatibleUi, isAllowedPluginModuleUrl, pageNeedsReload } from '@/host/clientBootGraph';
import { useClientModule } from '@/host/useClientModule';
import { useSessionLease } from '@/host/sessionLease';
import { settingsModuleUrl } from '@/host/settings/catalog';

export function useSurface(
  assembly: UiAssemblyDto, session: string | null, authority: string | undefined, role: Role, enabled = true,
) {
  const live = resolveSurface(assembly, role);
  const id = live.owner;
  const { target, key, slot: slotName, provider } = live.surface;
  const settings = target === 'settings';
  const view = settings || (!live.legacy && target !== 'view') ? undefined : assembly.views.find(row =>
    row.plugin_id === id && row.full_view_id === id + ':' + key &&
    (live.legacy || (row.view.id === key && row.view.renderer === 'client_module')));
  const section = settings ? assembly.settings_sections.find(row =>
    row.plugin_id === id && row.settings_view?.id === key) : undefined;
  const slot = !view && !settings && (slotName || live.legacy) ? assembly.slots.find(row =>
    row.plugin_id === id && row.slot === (slotName ?? 'rightbar.tab.body') && (slotName || row.tab) &&
    row.id === key && (live.legacy || row.renderer === 'client_module')) : undefined;
  const url = view?.module_url ?? settingsModuleUrl(section) ?? slot?.module_url ?? undefined;
  const entry = view?.view.entry ?? section?.settings_view?.entry ?? (slot ? slot.entry : live.legacy ? url : undefined);

  const viewOnly = target === 'view' && role !== 'workspace';
  const onDemand = !provider && assembly.on_demand_views?.some(fullId => fullId.startsWith(id + ':'));
  const scoped = !!assembly.session_plugins?.includes(id);
  const parallel = !!assembly.parallel_plugins?.includes(id);
  const standalone = role === 'standalone';
  const active = enabled && !onDemand && assembly.active_plugins.includes(id) &&
    (!viewOnly || role === 'chat' || standalone || parallel);
  const unsupported = !live.valid ||
    (active && standalone && !!view && (scoped || !parallel || !isStandalone(view,assembly)));
  const authorized = live.legacy || (url && isAllowedPluginModuleUrl(url,id));
  const current = entry && active && authorized && !unsupported ? url : undefined;
  const page = !scoped && role !== 'plan' && active && parallel;
  const backendOnly = live.legacy && !!slotName && !page && !scoped && !view && !assembly.slots.some(row => row.plugin_id === id);
  const ticket = useSessionLease(id, scoped || page ? current : undefined, session, authority, page);
  const lease = ticket.lease;

  // A publication may select a new local key while a page or session is still
  // rendering a previous revision. Never apply its adapter to the old module.
  const pinned = lease ? resolveSurface(lease.assembly, role) : live;
  const selected = pinned.surface;
  const boundSlot = selected.slot && lease ? lease.assembly.slots?.find(row => row.plugin_id === id &&
    row.slot === selected.slot && row.id === selected.key && row.renderer === 'client_module' &&
    row.module_url === lease.entry) : slot;
  const missingSlot = !!selected.slot && !!lease && !boundSlot;
  const missingView = !!lease && selected.target === 'view' && (!pinned.legacy || standalone) &&
    (lease.plugin_id !== id || !lease.assembly.views?.some(row => row.plugin_id === id && row.full_view_id === id + ':' + selected.key &&
      row.view.id === selected.key && row.view.renderer === 'client_module' && (pinned.legacy || row.module_url === lease.entry) &&
      (!standalone || (isStandalone(row,lease.assembly) && !lease.assembly.session_plugins?.includes(id) &&
        lease.assembly.parallel_plugins?.includes(id)))));
  const incompatible = unsupported || !pinned.valid || missingView ||
    (!!lease && !pinned.legacy && !lease.graph.plugins.some(row => row.plugin_id === id && row.sandbox));
  const selector = role === 'model-selector';
  const loaded = useClientModule(id, incompatible || missingSlot ? undefined : page || (scoped && session) ? lease?.entry : current,
    selector ? 'ActiveModelSelector' : selected.target === 'view' ? selected.key : boundSlot?.export_name ?? 'default', undefined,
    selected.target === 'view' ? 'views' : undefined, lease?.generation ?? assembly.plugin_generations?.[id],
    lease, selector ? composerSlot : selected.slot, selected.provider);
  const error = incompatible ? new IncompatibleUi() : undefined;
  const pageUpdate = page && !!lease && !!current && (selected.key !== key || pageNeedsReload(lease,current));
  return { id, key:selected.key, active, entry, scoped, page, pageUpdate, lease, backendOnly, viaSlot:!!slot && !view,
    loaded: error ? {...loaded,error} : ticket.error ? { ...loaded, error:ticket.error, retry:ticket.retry } : loaded,
    denied: active && (!current || missingSlot || incompatible) };
}
