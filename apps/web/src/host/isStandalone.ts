import type { UiAssemblyViewDto } from '@/generated/UiAssemblyViewDto';

export function isStandalone({ plugin_id, full_view_id, view }: UiAssemblyViewDto): boolean {
  if (view.renderer !== 'client_module') return false;
  if (view.nav_group === 'standalone') return true;
  // Bot moved to Work in 0.5.1 but still depends on its retained provider
  // for drafts, recovery and the header. Keep the same overlay across updates.
  return plugin_id === 'agistack.bot' && full_view_id === 'agistack.bot:workspace' &&
    view.id === 'workspace' && view.nav_group === 'work' && view.chrome === 'standard' && !!view.entry;
}
