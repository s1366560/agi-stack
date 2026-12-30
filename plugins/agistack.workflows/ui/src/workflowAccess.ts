import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';

// The host requires the read/write grants per route. Global registration
// requires platform administration as well, even for tenant administrators.
export function workflowAccess(sdk: PluginUiSdk) {
  const user = sdk.auth.getPrincipal();
  if (!user) return 'none';
  if (user.role === 'superadmin' || ['local_ipc','system'].includes(user.auth_method)) return 'register';
  const granted = (required:string) => user.permissions.some(p => p === required ||
    (p.endsWith('*') && required.startsWith(p.slice(0,-1))));
  if (!granted('agistack.workflows:read')) return 'none';
  return granted('agistack.workflows:write') ? 'run' : 'read';
}
