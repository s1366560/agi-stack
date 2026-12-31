import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';
import type { CuaApplicationDecisionRequest } from '@agistack/cua-contracts/generated/CuaApplicationDecisionRequest';
import type { CuaApplicationIdRequest } from '@agistack/cua-contracts/generated/CuaApplicationIdRequest';
import type { CuaApplicationStateDto } from '@agistack/cua-contracts/generated/CuaApplicationStateDto';
import type { CuaPermissionActionRequest } from '@agistack/cua-contracts/generated/CuaPermissionActionRequest';
import type { CuaStatusDto } from '@agistack/cua-contracts/generated/CuaStatusDto';
import type { CuaSystemInputConfigDto } from '@agistack/cua-contracts/generated/CuaSystemInputConfigDto';
import type { CuaSystemPermission } from '@agistack/cua-contracts/generated/CuaSystemPermission';
import type { CuaSystemPermissionStateDto } from '@agistack/cua-contracts/generated/CuaSystemPermissionStateDto';
import type { SetSystemInputBlockedRequest } from '@agistack/cua-contracts/generated/SetSystemInputBlockedRequest';

function postJson<T>(sdk: PluginUiSdk, path: string, body: unknown): Promise<T> {
  return sdk.routes.fetch<T>(path, {
    method: 'POST',
    headers: { 'content-type': 'application/json' },
    body: JSON.stringify(body),
  });
}

export function fetchCuaStatus(sdk: PluginUiSdk, sessionId?: string | null): Promise<CuaStatusDto> {
  return sdk.routes.fetch<CuaStatusDto>(sessionId ? `/status?session_id=${encodeURIComponent(sessionId)}` : '/status');
}

export async function resetCuaInput(sdk: PluginUiSdk, sessionId: string): Promise<void> {
  const receipt = await postJson<unknown>(sdk, '/reset', { session_id: sessionId });
  if (!receipt || typeof receipt !== 'object' || !('reset' in receipt) || receipt.reset !== true
      || !('session_id' in receipt) || receipt.session_id !== sessionId) {
    throw new Error('Unconfirmed input reset');
  }
}

export function fetchSystemPermissions(sdk: PluginUiSdk): Promise<CuaSystemPermissionStateDto> {
  return sdk.routes.fetch<CuaSystemPermissionStateDto>('/access/system');
}

export function fetchSavedApplications(sdk: PluginUiSdk): Promise<CuaApplicationStateDto> {
  return sdk.routes.fetch<CuaApplicationStateDto>('/access/applications');
}

export function saveApplicationDecision(
  sdk: PluginUiSdk,
  body: CuaApplicationDecisionRequest,
): Promise<CuaApplicationStateDto> {
  return postJson<CuaApplicationStateDto>(sdk, '/access/decision', body);
}

export function fetchApplicationIcons(sdk: PluginUiSdk): Promise<Record<string, string>> {
  return sdk.routes.fetch<Record<string, string>>('/access/icons');
}

export function fetchSystemInputConfig(sdk: PluginUiSdk): Promise<CuaSystemInputConfigDto> {
  return sdk.routes.fetch<CuaSystemInputConfigDto>('/access/system-input');
}

export function setSystemInputBlocked(
  sdk: PluginUiSdk,
  blocked: boolean,
): Promise<CuaSystemInputConfigDto> {
  const body: SetSystemInputBlockedRequest = { blocked };
  return postJson<CuaSystemInputConfigDto>(sdk, '/access/system-input', body);
}

export function requestSystemPermission(
  sdk: PluginUiSdk,
  permission: CuaSystemPermission,
  locale: string,
): Promise<CuaSystemPermissionStateDto> {
  const body: CuaPermissionActionRequest = { permission, locale };
  return postJson<CuaSystemPermissionStateDto>(sdk, '/access/request-permission', body);
}

export function openSystemPermissionSettings(
  sdk: PluginUiSdk,
  permission: CuaSystemPermission,
  locale: string,
): Promise<{ opened: boolean }> {
  const body: CuaPermissionActionRequest = { permission, locale };
  return postJson<{ opened: boolean }>(sdk, '/access/open-settings', body);
}

export function revokeApplicationGrant(
  sdk: PluginUiSdk,
  id: string,
  revision?: string,
): Promise<{ revoked: boolean; id: string }> {
  const body: CuaApplicationIdRequest = { id, revision };
  return postJson<{ revoked: boolean; id: string }>(sdk, '/access/revoke', body);
}

export function retryApplicationApproval(
  sdk: PluginUiSdk,
  id: string,
  revision?: string,
): Promise<{ cleared: boolean; id: string }> {
  const body: CuaApplicationIdRequest = { id, revision };
  return postJson<{ cleared: boolean; id: string }>(sdk, '/access/retry-approval', body);
}
