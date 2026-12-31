import { createTestUiSdk } from '@agistack/plugin-testkit/ui';

export function scheduleTestSdk(options: Parameters<typeof createTestUiSdk>[1]) {
  const host = createTestUiSdk('agistack.orchestration', options);
  host.sdk.auth.getPrincipal = () => ({
    tenant_id:'default', user_id:'user', email:'', role:'member', auth_method:'local',
    permissions:['agistack.orchestration:read', 'agistack.orchestration:write'],
  });
  return host;
}
