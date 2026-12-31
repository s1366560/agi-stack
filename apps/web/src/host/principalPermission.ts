import type { PrincipalDto } from '@/generated/PrincipalDto';

// The Git review adapter requires a platform principal even when a tenant
// administrator was granted all tenant-level permissions.
export function isPlatformPrincipal(principal: PrincipalDto | null) {
  return !!principal && (principal.role === 'superadmin' || ['local_ipc','system'].includes(principal.auth_method));
}

// Mirrors PrincipalContext::has_permission for scheduling work. The server
// authenticates and authorizes each HTTP request and WS command independently.
export function principalPermission(principal: PrincipalDto | null, required: string) {
  if (!principal) return false;
  if (isPlatformPrincipal(principal)) return true;
  return principal.permissions.some(p => p === required || (p.endsWith('*') && required.startsWith(p.slice(0,-1))));
}

export function canPreviewDelivery(principal: PrincipalDto | null) {
  return principalPermission(principal, 'agistack.deliverables:read') &&
    principalPermission(principal, 'agistack.agent-runtime:read');
}
