import { useMemo } from 'react';
import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import { usePackageComposition } from '@/plugins/packages/composition';
import { botOwner, surfaceViewId } from '@/plugins/packages/surfacePolicy';
import { isStandalone } from '../isStandalone';
import { canOpen } from '../settings/catalog';

function canvasFor(assembly:UiAssemblyDto, bot:boolean, workflows:boolean, selected?:string) {
  const canvasViews = assembly.views.filter(v => (bot || v.plugin_id !== botOwner) && !isStandalone(v,assembly));
  const agent = surfaceViewId(assembly,'chat');
  const chatView = canvasViews.find(v => v.full_view_id === agent && v.plugin_id === 'agistack.agent-runtime')?.full_view_id;
  const requested = selected && (selected === 'host:workflows' && workflows ||
    selected === 'host:plugins' && canOpen(selected,assembly.host_access) ||
    canvasViews.some(v => v.full_view_id === selected));
  const first = canvasViews[0];
  const fallback = chatView && first?.plugin_id === 'agistack.agent-runtime' ? chatView : first?.full_view_id;
  return { canvasViews, chatView, activeViewId: requested ? selected : fallback ?? (workflows ? 'host:workflows' : 'host:plugins') };
}

export function useShellViews(published:UiAssemblyDto, session:string|null, authority:string, bot:boolean,
  workflows:boolean, selected?:string, overlayId?:string) {
  const live = useMemo(() => canvasFor(published,bot,workflows,selected),[published,bot,workflows,selected]);
  const composition = usePackageComposition(published,session,authority,live.activeViewId,overlayId,workflows);
  const assembly = composition.navigation;
  const canvas = useMemo(() => assembly === published ? live : canvasFor(assembly,bot,workflows,selected),
    [assembly,published,live,bot,workflows,selected]);
  const overlay = assembly.views.find(v => v.full_view_id === overlayId &&
    (bot || v.plugin_id !== botOwner) && isStandalone(v,assembly));
  return {...canvas,composition,assembly,overlay};
}
