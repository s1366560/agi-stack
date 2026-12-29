import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';

// Mirror PrincipalContext::has_permission. The agent runtime checks each session again.
export function teamAccess(sdk: PluginUiSdk, operation: 'read'|'write') {
  const user = sdk.auth.getPrincipal();
  if (!user) return false;
  if (user.role === 'superadmin' || ['local_ipc','system'].includes(user.auth_method)) return true;
  const required = 'agistack.agent-runtime:' + operation;
  return user.permissions.some(p => p === required || (p.endsWith('*') && required.startsWith(p.slice(0,-1))));
}
