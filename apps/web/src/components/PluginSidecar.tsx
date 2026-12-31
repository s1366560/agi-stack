import { SidecarStatus, type SidecarRoutes } from '@/host/SidecarSettings';
import type { InstalledPluginDto } from '@/generated/InstalledPluginDto';
import type { PluginEditorOptions } from './PluginInstalledTab';

export interface SidecarOptions {
  sidecarRoutes?: (id:string) => SidecarRoutes | undefined;
  canManageMcp?: boolean;
}

// Only an installed, active sidecar can opt into diagnostics. A catalog entry
// alone must never trigger a request or supply a URL, a payload or credentials.
export function sidecarRenderer(plugins: InstalledPluginDto[] | undefined, refreshing:boolean,
  { access, sections, sidecarRoutes, canManageMcp, onConfigure }: PluginEditorOptions & SidecarOptions) {
  const active = new Map(plugins?.filter(p =>
    p.enabled && p.kind === 'mcp' && p.state === 'active' && p.ui_schema?.status_path === '/status' &&
    p.routes.some(r => r.method === 'GET' && r.path === '/status')
  ).map(p => [p.id,p]));
  return (id:string) => {
    const plugin = active.get(id);
    const routes = plugin && sidecarRoutes?.(id);
    if (!plugin || !routes) return null;
    const canReconnect = access.can_manage_plugins && canManageMcp &&
      plugin.ui_schema.reconnect_path === '/reconnect' &&
      plugin.routes.some(r => r.method === 'POST' && r.path === '/reconnect' && r.permission === 'agistack.mcp:manage');
    return <SidecarStatus key={plugin.version} pluginId={id} routes={routes}
      revision={plugin.config_revision} saving={refreshing} canReconnect={canReconnect}
      onConfigure={onConfigure && access.can_manage_plugins && sections?.some(s=>s.plugin_id === id)
        ? () => onConfigure(plugin) : undefined} />;
  };
}
