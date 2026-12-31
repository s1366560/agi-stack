import type { OperationReceipt } from '@agistack/plugin-contracts/generated/OperationReceipt';
import type { SessionEventDto } from '@agistack/plugin-contracts/generated/SessionEventDto';
import type { PluginUiSdk } from '@agistack/plugin-ui-sdk';

export function operationPath(id: string) {
  return '/operations/' + encodeURIComponent(id);
}

export function receiptPath(sessionId: string, operationId: string) {
  return operationPath(operationId) + '?session_id=' + encodeURIComponent(sessionId);
}

export function operationBindings(events: readonly SessionEventDto[]) {
  const bindings = new Map<number, string>();
  for (const {payload} of events) {
    if (payload.type !== 'plugin_custom' || payload.data.plugin_id !== 'agistack.agent-runtime' ||
        payload.data.event_type !== 'operation.bound.v1') continue;
    const data = payload.data.payload;
    if (data && typeof data === 'object' && 'turn' in data && typeof data.turn === 'number' &&
        'message' in data && typeof data.message === 'string' && data.message.startsWith('op-') && data.message.length > 3) {
      bindings.set(data.turn, data.message.slice(3));
    }
  }
  return bindings;
}

// A lost POST reply is reconciled with GET, including any child committed before disconnect.
export async function latestReceipt(
  routes: Pick<PluginUiSdk['routes'], 'fetch'>, sessionId: string, operationId: string,
) {
  const visited = new Set<string>();
  let id = operationId;
  while (id && !visited.has(id) && visited.size < 16) {
    visited.add(id);
    const receipt: OperationReceipt = await routes.fetch<OperationReceipt>(
      receiptPath(sessionId, id));
    if (receipt.operation_id !== id || receipt.session_id !== sessionId) throw new Error();
    if (receipt.desktop_review || !receipt.successor_id ||
        (receipt.status === 'failed' && receipt.failure?.actions.includes('resume'))) return receipt;
    id = receipt.successor_id;
  }
  throw new Error();
}
