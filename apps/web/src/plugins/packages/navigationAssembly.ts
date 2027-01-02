import type { UiAssemblyDto } from '@/generated/UiAssemblyDto';
import type { UiLeaseDto } from '@/generated/UiLeaseDto';
import { resolveSurface, surfaceViewId } from './surfacePolicy';

// The published assembly determines grants. An already authorized page owns
// its entry until reload, including a metadata-only switch between two views
// in the same module. Never copy unrelated contributions or grants from it.
export function navigationAssembly(published:UiAssemblyDto, agent?:UiLeaseDto, bot?:UiLeaseDto) {
  let result = published;
  for (const [role,lease] of [['chat',agent],['standalone',bot]] as const) {
    if (!lease) continue;
    const live = surfaceViewId(published,role);
    const pinned = surfaceViewId(lease.assembly,role);
    const {owner} = resolveSurface(published,role);
    if (!live || !pinned || live === pinned || lease.plugin_id !== owner) continue;
    const view = lease.assembly.views?.find(row => row.plugin_id === owner &&
      row.full_view_id === pinned && row.module_url === lease.entry);
    if (!view) continue;
    const surface_bindings = {...result.surface_bindings};
    const binding = lease.assembly.surface_bindings?.[owner];
    if (binding) surface_bindings[owner] = binding;
    else delete surface_bindings[owner];
    const views = result.views.flatMap(row => {
      if (row.plugin_id !== owner) return [row];
      if (row.full_view_id === pinned) return [];
      if (row.full_view_id !== live) return [row];
      // If both keys already existed, the unselected one remains a regular
      // view. Never try to load a newly published entry on the old page.
      return lease.assembly.views.some(item => item.plugin_id === owner && item.full_view_id === live)
        ? [view,row] : [view];
    });
    result = {...result,views,surface_bindings};
  }
  return result;
}
