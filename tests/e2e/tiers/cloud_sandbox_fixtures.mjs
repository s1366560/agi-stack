import assert from 'node:assert/strict';
import { startMockLlm } from '../lib/mock_llm.mjs';
import { allowLoopbackNetworkPolicy } from '../lib/phase_mocks.mjs';

// Cloud starts with strict egress. Authorize the loopback fixtures before
// configuring the model, including when the test restarts the Cloud host.
export async function configureCloudSandboxTurns(host, auth, cleanup) {
  assert.equal(host.profile, 'cloud');
  await allowLoopbackNetworkPolicy(host, auth);
  const mockLlm = await startMockLlm();
  cleanup.add(() => mockLlm.close());
  assert.equal((await host.configureMockLlm(mockLlm, { auth })).ok, true);
  await host.json('PUT', '/api/v1/p/agistack.agent-runtime/permissions', {
    auth, json: { preset: 'full_access' },
  });
  return mockLlm;
}
