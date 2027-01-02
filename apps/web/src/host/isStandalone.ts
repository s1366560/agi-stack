import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { UiAssemblyViewDto } from '@/generated/UiAssemblyViewDto';
import { botOwner, surfaceViewId } from '@/plugins/packages/surfacePolicy';

export function isStandalone({ plugin_id, full_view_id, view }: UiAssemblyViewDto, assembly?: UiAssemblyDto): boolean {
  if (view.renderer !== 'client_module') return false;
  if (plugin_id !== botOwner) return view.nav_group === 'standalone';
  // The retained provider and its launcher must agree on the authorized
  // local entry even when the package contributes several Work views.
  return full_view_id === surfaceViewId(assembly, 'standalone') && full_view_id === plugin_id + ':' + view.id &&
    (view.nav_group === 'standalone' || (view.nav_group === 'work' && view.chrome === 'standard' && !!view.entry));
}
