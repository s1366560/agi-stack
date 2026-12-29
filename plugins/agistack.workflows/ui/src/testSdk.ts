import { createTestUiSdk } from '@agistack/plugin-testkit/ui';

export function workflowTestSdk(options: Parameters<typeof createTestUiSdk>[1]) {
  const host = createTestUiSdk('agistack.workflows',options);
  host.sdk.auth.getPrincipal = () => ({
    tenant_id:'tenant',user_id:'user',email:'',role:'member',permissions:[],auth_method:'local_ipc',
  });
  return host;
}
