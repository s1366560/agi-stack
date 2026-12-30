import { createTestUiSdk } from '@agistack/plugin-testkit/ui';

export function memoryTestSdk(...args:Parameters<typeof createTestUiSdk>) {
  const host = createTestUiSdk(...args);
  host.sdk.auth.getPrincipal = () => ({tenant_id:'',user_id:'test',role:'member',auth_method:'jwt',email:'',
    permissions:['agistack.memory-graph:read','agistack.memory-graph:write']});
  return host;
}
